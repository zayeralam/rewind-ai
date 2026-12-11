import asyncio
import json
import sqlite3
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


def test_llm_exceptions_replay_without_reinvoking_provider(tmp_path):
    database_path = tmp_path / "exception.sqlite3"
    live_engine = rewind_ai.init_live(database_path)
    calls = []

    def failing_provider(prompt):
        calls.append(prompt)
        raise RuntimeError("provider failed")

    live_llm = rewind_ai.wrap_llm(failing_provider, model="mock-model", engine=live_engine)
    with pytest.raises(RuntimeError, match="provider failed"):
        live_llm("request")
    run_id = live_engine.run_id()
    live_engine.flush()

    replay_engine = rewind_ai.init_replay(run_id, database_path)
    replay_llm = rewind_ai.wrap_llm(
        failing_provider, model="mock-model", engine=replay_engine
    )
    with pytest.raises(RuntimeError, match="provider failed"):
        replay_llm("request")
    assert calls == ["request"]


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


def test_guardrail_blocks_are_persisted_for_ci_reporting(tmp_path):
    database_path = tmp_path / "guardrail.sqlite3"
    engine = rewind_ai.init_live(database_path)

    @rewind_ai.tool(name="rm -rf", engine=engine)
    def blocked_tool(command):
        raise AssertionError("a blocked tool must not execute")

    with pytest.raises(ValueError, match="guardrail denied"):
        blocked_tool("/")
    run_id = engine.run_id()
    engine.flush()

    with sqlite3.connect(database_path) as connection:
        rows = connection.execute(
            "SELECT kind FROM trace_events WHERE run_id = ?", (run_id,)
        ).fetchall()
    assert [json.loads(row[0]) for row in rows] == ["GuardrailBlock"]


def test_tool_replay_returns_recorded_result_without_running_tool(tmp_path):
    database_path = tmp_path / "tools.sqlite3"
    calls = []

    live_engine = rewind_ai.init_live(database_path)

    @rewind_ai.tool(name="side_effect", engine=live_engine)
    def side_effect(value: str):
        calls.append(value)
        return {"saved": value}

    assert side_effect("first") == {"saved": "first"}
    run_id = live_engine.run_id()
    live_engine.flush()
    with sqlite3.connect(database_path) as connection:
        payload_json = connection.execute(
            "SELECT payload_json FROM trace_events WHERE run_id = ? AND step_index = 0",
            (run_id,),
        ).fetchone()[0]
    payload = json.loads(payload_json)
    assert payload["schema"] == {
        "name": "side_effect",
        "parameters": {
            "type": "object",
            "properties": {"value": {"type": "string"}},
            "required": ["value"],
            "additionalProperties": False,
        },
    }

    replay_engine = rewind_ai.init_replay(run_id, database_path)

    @rewind_ai.tool(name="side_effect", engine=replay_engine)
    def replayed_side_effect(value: str):
        calls.append(value)
        return {"unexpected": value}

    assert replayed_side_effect("first") == {"saved": "first"}
    assert calls == ["first"]


def test_tool_replay_skips_nested_calls_and_advances_to_recorded_result(tmp_path):
    database_path = tmp_path / "nested-tool.sqlite3"
    live_engine = rewind_ai.init_live(database_path)
    nested_calls = []
    tool_calls = []
    external_calls = []

    def make_tool(active_engine, nested_llm):
        @rewind_ai.tool(name="nested_tool", engine=active_engine)
        def nested_tool(value):
            nested_llm("inside-tool")
            tool_calls.append(value)
            return {"value": value}

        return nested_tool

    def nested_provider(prompt):
        nested_calls.append(prompt)
        return {"nested": prompt}

    live_nested_llm = rewind_ai.wrap_llm(
        nested_provider, model="mock-model", engine=live_engine
    )
    live_tool = make_tool(live_engine, live_nested_llm)
    assert live_tool("live") == {"value": "live"}

    def external_provider(prompt):
        external_calls.append(prompt)
        return {"external": prompt}

    live_external_llm = rewind_ai.wrap_llm(
        external_provider, model="mock-model", engine=live_engine
    )
    expected_external = live_external_llm("after-tool")
    run_id = live_engine.run_id()
    live_engine.flush()

    replay_engine = rewind_ai.init_replay(run_id, database_path)
    replay_nested_llm = rewind_ai.wrap_llm(
        nested_provider, model="mock-model", engine=replay_engine
    )
    replay_tool = make_tool(replay_engine, replay_nested_llm)
    replay_external_llm = rewind_ai.wrap_llm(
        external_provider, model="mock-model", engine=replay_engine
    )

    assert replay_tool("live") == {"value": "live"}
    assert replay_external_llm("after-tool") == expected_external
    assert nested_calls == ["inside-tool"]
    assert tool_calls == ["live"]
    assert external_calls == ["after-tool"]


def test_tool_replay_mismatch_fails_before_side_effect_and_fork_uses_override(tmp_path):
    database_path = tmp_path / "tool-mismatch.sqlite3"
    calls = []
    live_engine = rewind_ai.init_live(database_path)

    @rewind_ai.tool(engine=live_engine)
    def side_effect(value):
        calls.append(value)
        return value

    assert side_effect("recorded") == "recorded"
    run_id = live_engine.run_id()
    live_engine.flush()

    mismatch_engine = rewind_ai.init_replay(run_id, database_path)

    @rewind_ai.tool(name="side_effect", engine=mismatch_engine)
    def mismatched_side_effect(value):
        calls.append(value)
        return value

    with pytest.raises(RuntimeError, match="replay mismatch"):
        mismatched_side_effect("different")
    assert calls == ["recorded"]

    fork_engine = rewind_ai.init_replay(
        run_id,
        database_path,
        fork_step=0,
        override_payload='{"manual":"override"}',
    )

    @rewind_ai.tool(name="side_effect", engine=fork_engine)
    def forked_side_effect(value):
        calls.append(value)
        return value

    assert forked_side_effect("changed") == {"manual": "override"}
    assert calls == ["recorded"]


def test_llm_usage_cost_is_charged_and_budget_exceeded_blocks_next_call(tmp_path):
    engine = rewind_ai.init_live(tmp_path / "budget.sqlite3", max_budget_usd=0.001)
    calls = []

    def provider(prompt, *, model="gpt-4o"):
        calls.append(prompt)
        return {
            "usage": {"prompt_tokens": 1_000, "completion_tokens": 1_000},
            "answer": "done",
        }

    llm = rewind_ai.wrap_llm(provider, model="gpt-4o", engine=engine)
    with pytest.raises(ValueError, match="budget exceeded"):
        llm("first")
    with pytest.raises(ValueError, match="budget exceeded"):
        llm("second")
    assert calls == ["first"]


def test_async_llm_usage_is_charged_before_returning(tmp_path):
    engine = rewind_ai.init_live(tmp_path / "async-budget.sqlite3", max_budget_usd=0.001)
    calls = []

    async def provider(prompt, *, model="gpt-4o"):
        calls.append(prompt)
        return {
            "usage": {"input_tokens": 1_000, "output_tokens": 1_000},
            "answer": "done",
        }

    llm = rewind_ai.wrap_llm(provider, model="gpt-4o", engine=engine)
    with pytest.raises(ValueError, match="budget exceeded"):
        asyncio.run(llm("first"))
    assert calls == ["first"]


@pytest.mark.parametrize("token_count", [-1, "1000", 1.5, True, None])
def test_malformed_provider_token_counts_are_rejected(tmp_path, token_count):
    engine = rewind_ai.init_live(tmp_path / f"invalid-token-{token_count}.sqlite3")

    def provider(prompt):
        return {
            "usage": {"prompt_tokens": token_count, "completion_tokens": 1},
            "answer": "done",
        }

    llm = rewind_ai.wrap_llm(provider, model="gpt-4o", engine=engine)
    with pytest.raises(ValueError, match="non-negative integer"):
        llm("prompt")


def test_invalid_secondary_token_alias_is_rejected_even_when_primary_exists(tmp_path):
    engine = rewind_ai.init_live(tmp_path / "invalid-secondary-token.sqlite3")

    def provider(prompt):
        return {
            "usage": {
                "prompt_tokens": 10,
                "input_tokens": "not-a-count",
                "completion_tokens": 1,
            },
            "cost_usd": 0.0001,
        }

    llm = rewind_ai.wrap_llm(provider, model="gpt-4o", engine=engine)
    with pytest.raises(ValueError, match="input_tokens"):
        llm("prompt")


def test_budget_check_after_provider_call_rejects_exact_budget(tmp_path):
    engine = rewind_ai.init_live(tmp_path / "exact-budget.sqlite3", max_budget_usd=0.0125)

    def provider(prompt):
        return {
            "usage": {"prompt_tokens": 1_000, "completion_tokens": 1_000},
            "answer": "done",
        }

    llm = rewind_ai.wrap_llm(provider, model="gpt-4o", engine=engine)
    with pytest.raises(ValueError, match="budget exceeded"):
        llm("prompt")


def test_tool_annotation_type_mismatch_is_rejected_before_execution(tmp_path):
    engine = rewind_ai.init_live(tmp_path / "types.sqlite3")
    calls = []

    @rewind_ai.tool(engine=engine)
    def typed_tool(count: int):
        calls.append(count)
        return count

    with pytest.raises(TypeError, match="does not match annotation"):
        typed_tool("not-an-integer")
    assert calls == []
