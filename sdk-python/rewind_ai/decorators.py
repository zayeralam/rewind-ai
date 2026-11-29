import functools
import inspect
import time

from ._runtime import encode_json, get_engine, record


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

        def validate_and_log_input(args, kwargs):
            active_engine = get_engine(engine)
            arguments_json = encode_json({"args": args, "kwargs": kwargs})
            active_engine.check_guardrail(tool_name, arguments_json)
            record(
                active_engine,
                "tool_call",
                {"tool": tool_name, "args": args, "kwargs": kwargs},
            )
            return active_engine

        if inspect.iscoroutinefunction(function):
            @functools.wraps(function)
            async def async_wrapper(*args, **kwargs):
                active_engine = validate_and_log_input(args, kwargs)
                started = time.perf_counter_ns()
                try:
                    result = await function(*args, **kwargs)
                except BaseException as error:
                    record(
                        active_engine,
                        "tool_result",
                        {"tool": tool_name, "error": repr(error)},
                        latency_us=(time.perf_counter_ns() - started) // 1_000,
                    )
                    raise
                record(
                    active_engine,
                    "tool_result",
                    {"tool": tool_name, "output": result},
                    latency_us=(time.perf_counter_ns() - started) // 1_000,
                )
                return result

            return async_wrapper

        @functools.wraps(function)
        def sync_wrapper(*args, **kwargs):
            active_engine = validate_and_log_input(args, kwargs)
            started = time.perf_counter_ns()
            try:
                result = function(*args, **kwargs)
            except BaseException as error:
                record(
                    active_engine,
                    "tool_result",
                    {"tool": tool_name, "error": repr(error)},
                    latency_us=(time.perf_counter_ns() - started) // 1_000,
                )
                raise
            record(
                active_engine,
                "tool_result",
                {"tool": tool_name, "output": result},
                latency_us=(time.perf_counter_ns() - started) // 1_000,
            )
            return result

        return sync_wrapper

    if _function is not None:
        return decorate(_function)
    return decorate
