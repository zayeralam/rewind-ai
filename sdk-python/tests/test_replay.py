import asyncio
import time

import rewind_ai
import pytest


def test_failed_llm_response_replays_without_calling_llm(tmp_path):
    database_path = tmp_path / "trace.sqlite3"
    live_engine = rewind_ai.init_live(database_path, max_budget_usd=1.0)
    calls = []

    def failing_llm(prompt, *, model="mock-model", temperature=0):
        calls.append(prompt)
        return {"error": "simulated provider failure", "prompt": prompt}

    live_llm = rewind_ai.wrap_llm(failing_llm, model="mock-model", engine=live_engine)
    expected = live_llm("please fail", temperature=0)
    assert expected["error"] == "simulated provider failure"
    assert calls == ["please fail"]
    run_id = live_engine.run_id()
    live_engine.flush()

    replay_engine = rewind_ai.init_replay(
        run_id,
        database_path,
    )
    replay_llm = rewind_ai.wrap_llm(failing_llm, model="mock-model", engine=replay_engine)
    start = time.perf_counter()
    replayed = replay_llm("please fail", temperature=0)
    elapsed = time.perf_counter() - start

    assert replayed == expected
    assert calls == ["please fail"]
    assert elapsed < 0.0005


def test_tool_guardrails_and_trace_decorators_support_sync_and_async(tmp_path):
    engine = rewind_ai.init_live(tmp_path / "decorators.sqlite3", max_budget_usd=0.5)
    invoked = []

    @rewind_ai.tool(engine=engine)
    def safe_tool(path):
        invoked.append(path)
        return "ok"

    assert safe_tool("/workspace/file.txt") == "ok"
    with pytest.raises(ValueError):
        safe_tool("../secret")
    assert invoked == ["/workspace/file.txt"]

    @rewind_ai.trace(max_budget_usd=0.5, engine=engine)
    def sync_function(value):
        return value + 1

    @rewind_ai.trace(max_budget_usd=0.5, engine=engine)
    async def async_function(value):
        return value + 2

    assert sync_function(1) == 2
    assert asyncio.run(async_function(1)) == 3
    engine.flush()
