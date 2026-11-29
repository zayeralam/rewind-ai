import os
import threading
from pathlib import Path

from ._rewind_core import PyRewindEngine

_engine = None
_engine_lock = threading.RLock()


def init_live(
    db_path=None,
    *,
    max_budget_usd=1.0,
    blocked_patterns=None,
    allowed_paths=None,
):
    global _engine
    if db_path is None:
        db_path = os.environ.get(
            "REWIND_AI_DB",
            str(Path.cwd() / "rewind-ai.db"),
        )
    with _engine_lock:
        _engine = PyRewindEngine.init_live(
            str(db_path),
            max_budget_usd,
            blocked_patterns,
            allowed_paths,
        )
        return _engine


def init_replay(
    target_run_id,
    db_path=None,
    *,
    fork_step=None,
    override_payload=None,
    max_budget_usd=1.0,
    blocked_patterns=None,
    allowed_paths=None,
):
    global _engine
    if db_path is None:
        db_path = os.environ.get(
            "REWIND_AI_DB",
            str(Path.cwd() / "rewind-ai.db"),
        )
    with _engine_lock:
        _engine = PyRewindEngine.init_replay(
            str(db_path),
            target_run_id,
            fork_step,
            override_payload,
            max_budget_usd,
            blocked_patterns,
            allowed_paths,
        )
        return _engine


def init_from_env():
    mode = os.environ.get("REWIND_MODE", "").upper()
    if mode == "REPLAY":
        target_run_id = os.environ.get("REWIND_RUN_ID")
        if not target_run_id:
            raise ValueError("REWIND_RUN_ID is required when REWIND_MODE=REPLAY")
        fork_value = os.environ.get("REWIND_FORK_STEP")
        try:
            fork_step = int(fork_value) if fork_value is not None else None
        except ValueError as error:
            raise ValueError("REWIND_FORK_STEP must be a non-negative integer") from error
        if fork_step is not None and fork_step < 0:
            raise ValueError("REWIND_FORK_STEP must be a non-negative integer")
        return init_replay(
            target_run_id,
            fork_step=fork_step,
            override_payload=os.environ.get("REWIND_OVERRIDE"),
        )
    return init_live()


def get_engine(engine=None, max_budget_usd=None):
    if engine is not None:
        if max_budget_usd is not None:
            engine.set_max_budget_usd(max_budget_usd)
        return engine
    with _engine_lock:
        if _engine is None:
            budget = 1.0 if max_budget_usd is None else max_budget_usd
            mode = os.environ.get("REWIND_MODE", "").upper()
            if mode == "REPLAY":
                replay_engine = init_from_env()
                replay_engine.set_max_budget_usd(budget)
                return replay_engine
            return init_live(max_budget_usd=budget)
        if max_budget_usd is not None:
            _engine.set_max_budget_usd(max_budget_usd)
        return _engine


def encode_json(value):
    import json

    def serialize_object(obj):
        for method_name in ("model_dump", "dict"):
            method = getattr(obj, method_name, None)
            if callable(method):
                return method()
        return repr(obj)

    return json.dumps(
        value,
        sort_keys=True,
        separators=(",", ":"),
        default=serialize_object,
    )


def record(
    engine,
    kind,
    value,
    *,
    step_hash="",
    latency_us=0,
    cost_usd=0.0,
    step_index=None,
):
    if step_index is None:
        step_index = engine.next_step_index()
    engine.record_event(
        step_index,
        step_hash,
        kind,
        encode_json(value),
        latency_us,
        cost_usd,
    )
    return step_index
