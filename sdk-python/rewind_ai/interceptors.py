import functools
import hashlib
import importlib
import inspect
import json
import math
import time
from decimal import Decimal

from ._runtime import encode_json, get_engine, record


def _step_hash(model, prompt, parameters):
    digest = hashlib.sha256()
    for value in (model, prompt, parameters):
        encoded = value.encode("utf-8")
        digest.update(len(encoded).to_bytes(8, "big"))
        digest.update(encoded)
    return digest.hexdigest()


def _call_context(args, kwargs, model):
    prompt = kwargs.get("messages", kwargs.get("prompt"))
    if prompt is None and args:
        prompt = args[0]
    effective_model = kwargs.get("model", model)
    parameters = {
        key: value
        for key, value in kwargs.items()
        if key not in {"messages", "prompt", "model"}
    }
    return (
        str(effective_model),
        encode_json(prompt),
        encode_json(parameters),
    )


def _decode_replay(payload, response_type=None):
    try:
        result = json.loads(payload)
    except (TypeError, json.JSONDecodeError):
        return payload
    if isinstance(result, dict) and "__rewind_exception__" in result:
        raise RuntimeError(result["__rewind_exception__"])
    if response_type is not None and isinstance(result, dict):
        validator = getattr(response_type, "model_validate", None)
        if callable(validator):
            return validator(result)
        parser = getattr(response_type, "parse_obj", None)
        if callable(parser):
            return parser(result)
    return result


_MODEL_PRICES_USD_PER_MILLION = {
    "gpt-4.1": (2.0, 8.0),
    "gpt-4.1-mini": (0.4, 1.6),
    "gpt-4.1-nano": (0.1, 0.4),
    "gpt-4o-mini": (0.15, 0.6),
    "gpt-4o": (2.5, 10.0),
    "gpt-4-turbo": (10.0, 30.0),
    "gpt-4": (30.0, 60.0),
    "gpt-3.5-turbo": (0.5, 1.5),
}
_FALLBACK_USD_PER_MILLION_TOKENS = (1.0, 1.0)


def _value(value, key):
    if isinstance(value, dict):
        return value.get(key)
    return getattr(value, key, None)


def _reported_token_count(usage, fields):
    reported = None
    for field in fields:
        if isinstance(usage, dict):
            present = field in usage
        else:
            present = hasattr(usage, field)
        if not present:
            continue
        value = _value(usage, field)
        if not isinstance(value, int) or isinstance(value, bool) or value < 0:
            raise ValueError(
                f"provider-reported token count {field!r} must be a non-negative integer"
            )
        if reported is None:
            reported = value
    return reported


def _token_estimate(value):
    encoded = encode_json(value).encode("utf-8")
    return (len(encoded) + 3) // 4


def _model_prices(model):
    model_name = str(model).lower()
    for known_model, prices in sorted(
        _MODEL_PRICES_USD_PER_MILLION.items(),
        key=lambda item: len(item[0]),
        reverse=True,
    ):
        if model_name == known_model or model_name.startswith(known_model + "-"):
            return prices
    return _FALLBACK_USD_PER_MILLION_TOKENS


def _llm_cost_usd(result, model, prompt, parameters):
    usage = _value(result, "usage")
    input_tokens = _reported_token_count(usage, ("prompt_tokens", "input_tokens"))
    output_tokens = _reported_token_count(
        usage, ("completion_tokens", "output_tokens")
    )
    for source in (usage, result):
        for field in ("cost_usd", "cost"):
            reported_cost = _value(source, field)
            if reported_cost is not None:
                try:
                    cost = float(reported_cost)
                except (TypeError, ValueError) as error:
                    raise ValueError("provider-reported cost must be numeric") from error
                if not math.isfinite(cost) or cost < 0:
                    raise ValueError("provider-reported cost must be finite and non-negative")
                return cost

    if input_tokens is None:
        input_tokens = _token_estimate({"prompt": prompt, "parameters": parameters})
    if output_tokens is None:
        output_tokens = _token_estimate(result)

    input_rate, output_rate = _model_prices(model)
    exact_cost = (
        Decimal(input_tokens) * Decimal(str(input_rate))
        + Decimal(output_tokens) * Decimal(str(output_rate))
    ) / Decimal(1_000_000)
    return float(exact_cost)


def _record_guardrail_violation(engine, reason, *, kind, step_hash, step_index):
    record(
        engine,
        "guardrail_block",
        {"kind": kind, "reason": str(reason)},
        step_hash=step_hash,
        step_index=step_index,
    )


def _record_llm_result(
    engine,
    result,
    *,
    model,
    prompt,
    parameters,
    step_hash,
    step_index,
    started,
    exception=None,
):
    try:
        cost_usd = _llm_cost_usd(result, model, prompt, parameters)
    except ValueError:
        try:
            engine.check_budget()
        except ValueError:
            pass
        raise
    budget_error = None
    try:
        engine.add_spend(cost_usd)
    except ValueError as error:
        budget_error = error
    payload = (
        {"__rewind_exception__": repr(exception)}
        if exception is not None
        else {"response": encode_json(result)}
    )
    record(
        engine,
        "llm_response",
        payload,
        step_hash=step_hash,
        latency_us=(time.perf_counter_ns() - started) // 1_000,
        cost_usd=cost_usd,
        step_index=step_index,
    )
    post_budget_error = None
    try:
        engine.check_budget()
    except ValueError as error:
        post_budget_error = error
    if budget_error is not None:
        _record_guardrail_violation(
            engine,
            budget_error,
            kind="llm_budget",
            step_hash=step_hash,
            step_index=engine.next_step_index(),
        )
        raise budget_error
    if post_budget_error is not None:
        _record_guardrail_violation(
            engine,
            post_budget_error,
            kind="llm_budget",
            step_hash=step_hash,
            step_index=engine.next_step_index(),
        )
        raise post_budget_error


def wrap_llm(callable_, *, model="unknown", engine=None, response_type=None):
    active_engine = get_engine(engine)

    def invoke(args, kwargs):
        model_name, prompt, parameters = _call_context(args, kwargs, model)
        step_hash = _step_hash(model_name, prompt, parameters)
        step_index = active_engine.next_step_index()
        try:
            active_engine.check_budget()
        except ValueError as error:
            _record_guardrail_violation(
                active_engine,
                error,
                kind="llm_budget",
                step_hash=step_hash,
                step_index=step_index,
            )
            raise
        cached = active_engine.check_replay(step_index, step_hash)
        if cached is not None:
            record(
                active_engine,
                "llm_response",
                {"response": cached},
                step_hash=step_hash,
                step_index=step_index,
            )
        return step_index, step_hash, cached, model_name, prompt, parameters

    if inspect.iscoroutinefunction(callable_):
        @functools.wraps(callable_)
        async def async_wrapper(*args, **kwargs):
            step_index, step_hash, cached, model_name, prompt, parameters = invoke(
                args, kwargs
            )
            if cached is not None:
                result = _decode_replay(cached, response_type)
                active_engine.check_budget()
                return result
            started = time.perf_counter_ns()
            try:
                result = await callable_(*args, **kwargs)
            except BaseException as error:
                _record_llm_result(
                    active_engine,
                    error,
                    model=model_name,
                    prompt=prompt,
                    parameters=parameters,
                    step_hash=step_hash,
                    step_index=step_index,
                    started=started,
                    exception=error,
                )
                raise
            _record_llm_result(
                active_engine,
                result,
                model=model_name,
                prompt=prompt,
                parameters=parameters,
                step_hash=step_hash,
                step_index=step_index,
                started=started,
            )
            return result

        return async_wrapper

    @functools.wraps(callable_)
    def sync_wrapper(*args, **kwargs):
        step_index, step_hash, cached, model_name, prompt, parameters = invoke(
            args, kwargs
        )
        if cached is not None:
            result = _decode_replay(cached, response_type)
            active_engine.check_budget()
            return result
        started = time.perf_counter_ns()
        try:
            result = callable_(*args, **kwargs)
        except BaseException as error:
            _record_llm_result(
                active_engine,
                error,
                model=model_name,
                prompt=prompt,
                parameters=parameters,
                step_hash=step_hash,
                step_index=step_index,
                started=started,
                exception=error,
            )
            raise
        _record_llm_result(
            active_engine,
            result,
            model=model_name,
            prompt=prompt,
            parameters=parameters,
            step_hash=step_hash,
            step_index=step_index,
            started=started,
        )
        return result

    return sync_wrapper


def _patch_target(owner, attribute, model, engine, response_type=None):
    original = getattr(owner, attribute, None)
    if not callable(original):
        return False
    if getattr(original, "__rewind_llm_wrapped__", False):
        return False
    wrapped = wrap_llm(
        original, model=model, engine=engine, response_type=response_type
    )
    wrapped.__rewind_llm_wrapped__ = True
    setattr(owner, attribute, wrapped)
    return True


def patch_openai(client=None, *, engine=None):
    if client is None:
        client = importlib.import_module("openai")
    engine = get_engine(engine)
    patched = 0
    try:
        response_type = importlib.import_module("openai.types.chat").ChatCompletion
    except (ImportError, AttributeError):
        response_type = None
    try:
        resource_completions = importlib.import_module(
            "openai.resources.chat.completions"
        )
    except ModuleNotFoundError as error:
        if error.name != "openai" and not error.name.startswith("openai.resources"):
            raise
        resource_completions = None

    if resource_completions is not None:
        for class_name in ("Completions", "AsyncCompletions"):
            endpoint_class = getattr(resource_completions, class_name, None)
            if endpoint_class is not None and _patch_target(
                endpoint_class, "create", "openai-chat", engine, response_type
            ):
                patched += 1

    endpoints = (
        (("chat", "completions"), "create", "openai-chat"),
        (("completions",), "create", "openai-completions"),
    )
    for path, attribute, model in endpoints:
        owner = client
        for part in path:
            owner = getattr(owner, part, None)
            if owner is None:
                break
        if owner is not None and _patch_target(
            owner, attribute, model, engine, response_type
        ):
            patched += 1

    resources = getattr(client, "resources", None)
    resource_chat = getattr(resources, "chat", None)
    nested_completions = getattr(resource_chat, "completions", None)
    for class_name in ("Completions", "AsyncCompletions"):
        endpoint_class = getattr(nested_completions, class_name, None)
        if endpoint_class is not None and _patch_target(
            endpoint_class, "create", "openai-chat", engine, response_type
        ):
            patched += 1

    if not patched:
        raise ValueError("no supported OpenAI completion endpoint was found")
    return patched


def patch_anthropic(client=None, *, engine=None):
    if client is None:
        client = importlib.import_module("anthropic")
    engine = get_engine(engine)
    resources = getattr(client, "resources", None)
    resources_messages = getattr(resources, "messages", None)
    if resources_messages is None:
        resources_messages = importlib.import_module("anthropic.resources.messages")
    response_type = getattr(getattr(client, "types", None), "Message", None)
    if response_type is None:
        try:
            response_type = importlib.import_module("anthropic.types").Message
        except (ImportError, AttributeError):
            response_type = None
    patched = 0
    for class_name in ("Messages", "AsyncMessages"):
        endpoint_class = getattr(resources_messages, class_name, None)
        if endpoint_class is not None and _patch_target(
            endpoint_class, "create", "anthropic-messages", engine, response_type
        ):
            patched += 1
    if not patched:
        raise ValueError("no supported Anthropic message endpoint was found")
    return patched
