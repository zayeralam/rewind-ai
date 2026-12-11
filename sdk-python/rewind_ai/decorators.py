import functools
import hashlib
import inspect
import json
import time
import typing

try:
    from types import UnionType
except ImportError:
    UnionType = None

from ._runtime import encode_json, get_engine, record

_UNION_TYPES = (typing.Union,) if UnionType is None else (typing.Union, UnionType)
_ANNOTATED_TYPE = getattr(typing, "Annotated", None)


def _matches_type(value, annotation):
    if annotation is inspect.Parameter.empty or annotation is typing.Any:
        return True

    origin = typing.get_origin(annotation)
    arguments = typing.get_args(annotation)
    if origin in _UNION_TYPES:
        return any(_matches_type(value, item) for item in arguments)
    if origin is typing.Literal:
        return any(type(value) is type(item) and value == item for item in arguments)
    if origin in (list, typing.List):
        item_type = arguments[0] if arguments else typing.Any
        return isinstance(value, list) and all(
            _matches_type(item, item_type) for item in value
        )
    if origin in (dict, typing.Dict):
        key_type, value_type = (
            arguments if len(arguments) == 2 else (typing.Any, typing.Any)
        )
        return (
            isinstance(value, dict)
            and all(_matches_type(key, key_type) for key in value)
            and all(_matches_type(item, value_type) for item in value.values())
        )
    if origin in (tuple, typing.Tuple):
        if not isinstance(value, (list, tuple)):
            return False
        if len(arguments) == 2 and arguments[1] is Ellipsis:
            return all(_matches_type(item, arguments[0]) for item in value)
        return len(value) == len(arguments) and all(
            _matches_type(item, item_type)
            for item, item_type in zip(value, arguments)
        )
    if _ANNOTATED_TYPE is not None and origin is _ANNOTATED_TYPE:
        return _matches_type(value, arguments[0])
    if annotation is bool:
        return type(value) is bool
    if annotation is int:
        return type(value) is int
    if annotation is float:
        return type(value) in (int, float)
    if annotation is str:
        return isinstance(value, str)
    if annotation is type(None):
        return value is None
    try:
        return isinstance(value, annotation)
    except TypeError:
        return False


def _validate_tool_arguments(function, args, kwargs):
    signature = inspect.signature(function)
    bound = signature.bind(*args, **kwargs)
    annotations = typing.get_type_hints(function)
    for name, value in bound.arguments.items():
        annotation = annotations.get(name, inspect.Parameter.empty)
        parameter = signature.parameters[name]
        if parameter.kind is inspect.Parameter.VAR_POSITIONAL:
            matches = all(_matches_type(item, annotation) for item in value)
        elif parameter.kind is inspect.Parameter.VAR_KEYWORD:
            matches = all(_matches_type(item, annotation) for item in value.values())
        else:
            matches = _matches_type(value, annotation)
        if not matches:
            raise TypeError(
                f"tool argument {name!r} does not match annotation {annotation!r}"
            )


def _json_schema_for_type(annotation):
    if annotation in (inspect.Parameter.empty, typing.Any):
        return {}
    if annotation is str:
        return {"type": "string"}
    if annotation is bool:
        return {"type": "boolean"}
    if annotation is int:
        return {"type": "integer"}
    if annotation is float:
        return {"type": "number"}
    if annotation is type(None):
        return {"type": "null"}

    origin = typing.get_origin(annotation)
    arguments = typing.get_args(annotation)
    if origin is typing.Literal:
        return {"enum": list(arguments)}
    if origin in _UNION_TYPES:
        return {"anyOf": [_json_schema_for_type(item) for item in arguments]}
    if origin in (list, typing.List):
        item_type = arguments[0] if arguments else typing.Any
        return {"type": "array", "items": _json_schema_for_type(item_type)}
    if origin in (dict, typing.Dict):
        value_type = arguments[1] if len(arguments) == 2 else typing.Any
        return {
            "type": "object",
            "additionalProperties": _json_schema_for_type(value_type),
        }
    if origin in (tuple, typing.Tuple):
        item_type = arguments[0] if arguments else typing.Any
        return {"type": "array", "items": _json_schema_for_type(item_type)}
    if _ANNOTATED_TYPE is not None and origin is _ANNOTATED_TYPE:
        return _json_schema_for_type(arguments[0])
    return {}


def _tool_schema(function, tool_name):
    signature = inspect.signature(function)
    try:
        annotations = typing.get_type_hints(function)
    except (NameError, TypeError):
        annotations = function.__annotations__
    properties = {}
    required = []
    additional_properties = False
    for name, parameter in signature.parameters.items():
        if parameter.kind is inspect.Parameter.VAR_POSITIONAL:
            continue
        if parameter.kind is inspect.Parameter.VAR_KEYWORD:
            additional_properties = _json_schema_for_type(
                annotations.get(name, inspect.Parameter.empty)
            ) or True
            continue
        properties[name] = _json_schema_for_type(
            annotations.get(name, inspect.Parameter.empty)
        )
        if parameter.default is inspect.Parameter.empty:
            required.append(name)
    schema = {
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": additional_properties,
    }
    return {"name": tool_name, "parameters": schema}


def _tool_replay_value(replay_json):
    import json

    payload = json.loads(replay_json)
    if isinstance(payload, dict) and payload.get("__rewind_fork_override") is True:
        return payload["payload"], None
    if isinstance(payload, dict) and "error" in payload:
        raise RuntimeError(payload["error"])
    if isinstance(payload, dict) and "output" in payload:
        return (
            payload["output"],
            payload.get("_rewind_result_step_index"),
        )
    raise ValueError("recorded tool result has an invalid payload")


def trace(_function=None, *, max_budget_usd=1.0, engine=None):
    def decorate(function):
        @functools.wraps(function)
        def call_input(args, kwargs):
            active_engine = get_engine(engine, max_budget_usd)
            payload = {"function": function.__qualname__, "args": args, "kwargs": kwargs}
            record(active_engine, "tool_call", payload)
            return active_engine

        if inspect.iscoroutinefunction(function):
            @functools.wraps(function)
            async def async_wrapper(*args, **kwargs):
                active_engine = call_input(args, kwargs)
                started = time.perf_counter_ns()
                try:
                    result = await function(*args, **kwargs)
                except BaseException as error:
                    record(
                        active_engine,
                        "tool_result",
                        {"error": repr(error), "function": function.__qualname__},
                        latency_us=(time.perf_counter_ns() - started) // 1_000,
                    )
                    raise
                record(
                    active_engine,
                    "tool_result",
                    {"output": result, "function": function.__qualname__},
                    latency_us=(time.perf_counter_ns() - started) // 1_000,
                )
                return result

            return async_wrapper

        @functools.wraps(function)
        def sync_wrapper(*args, **kwargs):
            active_engine = call_input(args, kwargs)
            started = time.perf_counter_ns()
            try:
                result = function(*args, **kwargs)
            except BaseException as error:
                record(
                    active_engine,
                    "tool_result",
                    {"error": repr(error), "function": function.__qualname__},
                    latency_us=(time.perf_counter_ns() - started) // 1_000,
                )
                raise
            record(
                active_engine,
                "tool_result",
                {"output": result, "function": function.__qualname__},
                latency_us=(time.perf_counter_ns() - started) // 1_000,
            )
            return result

        return sync_wrapper

    if _function is not None:
        return decorate(_function)
    return decorate


def tool(_function=None, *, name=None, engine=None):
    def decorate(function):
        tool_name = name or function.__name__
        tool_schema = _tool_schema(function, tool_name)

        def prepare_call(args, kwargs):
            _validate_tool_arguments(function, args, kwargs)
            active_engine = get_engine(engine)
            arguments_json = encode_json({"args": args, "kwargs": kwargs})
            digest = hashlib.sha256(
                (tool_name + arguments_json).encode("utf-8")
            ).hexdigest()
            step_index = active_engine.next_step_index()
            replay_json = active_engine.check_tool_replay(step_index, digest)
            if replay_json is None:
                try:
                    active_engine.check_guardrail(tool_name, arguments_json)
                except ValueError as error:
                    record(
                        active_engine,
                        "guardrail_block",
                        {
                            "tool": tool_name,
                            "arguments": json.loads(arguments_json),
                            "reason": str(error),
                        },
                        step_hash=digest,
                        step_index=step_index,
                    )
                    raise
            record(
                active_engine,
                "tool_call",
                {
                    "tool": tool_name,
                    "args": args,
                    "kwargs": kwargs,
                    "schema": tool_schema,
                },
                step_hash=digest,
                step_index=step_index,
            )
            return active_engine, step_index, digest, replay_json

        def record_tool_result(
            active_engine,
            call_step_index,
            step_hash,
            value,
            started,
            result_step_index=None,
        ):
            value["_rewind_call_step_index"] = call_step_index
            if result_step_index is None:
                result_step_index = active_engine.next_step_index()
            value["_rewind_result_step_index"] = result_step_index
            record(
                active_engine,
                "tool_result",
                value,
                step_hash=step_hash,
                latency_us=(time.perf_counter_ns() - started) // 1_000,
                step_index=result_step_index,
            )

        if inspect.iscoroutinefunction(function):
            @functools.wraps(function)
            async def async_wrapper(*args, **kwargs):
                active_engine, call_step_index, step_hash, replay_json = prepare_call(
                    args, kwargs
                )
                started = time.perf_counter_ns()
                if replay_json is not None:
                    result, result_step_index = _tool_replay_value(replay_json)
                    record_tool_result(
                        active_engine,
                        call_step_index,
                        step_hash,
                        {"tool": tool_name, "output": result},
                        started,
                        result_step_index,
                    )
                    if result_step_index is not None:
                        active_engine.advance_step_index(result_step_index + 1)
                    return result
                try:
                    result = await function(*args, **kwargs)
                except BaseException as error:
                    record_tool_result(
                        active_engine,
                        call_step_index,
                        step_hash,
                        {"tool": tool_name, "error": repr(error)},
                        started,
                    )
                    raise
                record_tool_result(
                    active_engine,
                    call_step_index,
                    step_hash,
                    {"tool": tool_name, "output": result},
                    started,
                )
                return result

            return async_wrapper

        @functools.wraps(function)
        def sync_wrapper(*args, **kwargs):
            active_engine, call_step_index, step_hash, replay_json = prepare_call(
                args, kwargs
            )
            started = time.perf_counter_ns()
            if replay_json is not None:
                result, result_step_index = _tool_replay_value(replay_json)
                record_tool_result(
                    active_engine,
                    call_step_index,
                    step_hash,
                    {"tool": tool_name, "output": result},
                    started,
                    result_step_index,
                )
                if result_step_index is not None:
                    active_engine.advance_step_index(result_step_index + 1)
                return result
            try:
                result = function(*args, **kwargs)
            except BaseException as error:
                record_tool_result(
                    active_engine,
                    call_step_index,
                    step_hash,
                    {"tool": tool_name, "error": repr(error)},
                    started,
                )
                raise
            record_tool_result(
                active_engine,
                call_step_index,
                step_hash,
                {"tool": tool_name, "output": result},
                started,
            )
            return result

        return sync_wrapper

    if _function is not None:
        return decorate(_function)
    return decorate
