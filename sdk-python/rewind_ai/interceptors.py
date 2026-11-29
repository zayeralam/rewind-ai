import functools
import hashlib
import importlib
import inspect
import json
import time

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


def _decode_replay(payload):
    try:
        return json.loads(payload)
    except (TypeError, json.JSONDecodeError):
        return payload


def wrap_llm(callable_, *, model="unknown", engine=None):
    active_engine = get_engine(engine)

    def invoke(args, kwargs):
        model_name, prompt, parameters = _call_context(args, kwargs, model)
        step_hash = _step_hash(model_name, prompt, parameters)
        step_index = active_engine.next_step_index()
        cached = active_engine.check_replay(step_index, step_hash)
        if cached is not None:
            record(
                active_engine,
                "llm_response",
                {"response": cached},
                step_hash=step_hash,
                step_index=step_index,
            )
        return step_index, step_hash, cached

    if inspect.iscoroutinefunction(callable_):
        @functools.wraps(callable_)
        async def async_wrapper(*args, **kwargs):
            step_index, step_hash, cached = invoke(args, kwargs)
            if cached is not None:
                return _decode_replay(cached)
            started = time.perf_counter_ns()
            result = await callable_(*args, **kwargs)
            record(
                active_engine,
                "llm_response",
                {"response": encode_json(result)},
                step_hash=step_hash,
                latency_us=(time.perf_counter_ns() - started) // 1_000,
                step_index=step_index,
            )
            return result

        return async_wrapper

    @functools.wraps(callable_)
    def sync_wrapper(*args, **kwargs):
        step_index, step_hash, cached = invoke(args, kwargs)
        if cached is not None:
            return _decode_replay(cached)
        started = time.perf_counter_ns()
        result = callable_(*args, **kwargs)
        record(
            active_engine,
            "llm_response",
            {"response": encode_json(result)},
            step_hash=step_hash,
            latency_us=(time.perf_counter_ns() - started) // 1_000,
            step_index=step_index,
        )
        return result

    return sync_wrapper


def _patch_target(owner, attribute, model, engine):
    original = getattr(owner, attribute, None)
    if not callable(original):
        return False
    setattr(owner, attribute, wrap_llm(original, model=model, engine=engine))
    return True


def patch_openai(client=None, *, engine=None):
    if client is None:
        client = importlib.import_module("openai")
    engine = get_engine(engine)
    patched = 0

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
        if owner is not None and _patch_target(owner, attribute, model, engine):
            patched += 1

    resources = getattr(client, "resources", None)
    resource_chat = getattr(resources, "chat", None)
    resource_completions = getattr(resource_chat, "completions", None)
    for class_name, model in (
        ("Completions", "openai-chat"),
        ("AsyncCompletions", "openai-chat"),
    ):
        endpoint_class = getattr(resource_completions, class_name, None)
        if endpoint_class is not None and _patch_target(
            endpoint_class, "create", model, engine
        ):
            patched += 1

    if not patched:
        raise ValueError("no supported OpenAI completion endpoint was found")
    return patched
