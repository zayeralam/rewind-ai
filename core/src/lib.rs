pub mod engine;
pub mod guardrails;
pub mod models;
pub mod wal;

#[cfg(feature = "python-extension")]
use pyo3::exceptions::{PyRuntimeError, PyValueError};
#[cfg(feature = "python-extension")]
use pyo3::prelude::*;
#[cfg(feature = "python-extension")]
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(feature = "python-extension")]
use std::sync::Arc;

#[cfg(feature = "python-extension")]
#[pyclass(name = "PyRewindEngine")]
struct PyRewindEngine {
    engine: engine::RewindEngine,
    run_id: models::RunId,
    next_step_index: AtomicU64,
}

#[cfg(feature = "python-extension")]
#[pymethods]
impl PyRewindEngine {
    #[staticmethod]
    #[pyo3(signature = (db_path, max_budget_usd=1.0, blocked_patterns=None, allowed_paths=None))]
    fn init_live(
        db_path: String,
        max_budget_usd: f64,
        blocked_patterns: Option<Vec<String>>,
        allowed_paths: Option<Vec<String>>,
    ) -> PyResult<Self> {
        let run_id = models::RunId::new();
        let store = Arc::new(
            wal::WalStore::open(db_path)
                .map_err(|error| PyRuntimeError::new_err(error.to_string()))?,
        );
        let policy = guardrails::GuardrailPolicy {
            max_budget_usd,
            blocked_patterns: blocked_patterns.unwrap_or_default(),
            allowed_paths: allowed_paths.unwrap_or_default(),
        };
        let engine = engine::RewindEngine::new(store, policy, engine::ExecutionMode::Live)
            .map_err(|error| PyRuntimeError::new_err(error.to_string()))?;
        Ok(Self {
            engine,
            run_id,
            next_step_index: AtomicU64::new(0),
        })
    }

    #[staticmethod]
    #[pyo3(signature = (db_path, target_run_id, fork_step=None, override_payload=None, max_budget_usd=1.0, blocked_patterns=None, allowed_paths=None))]
    fn init_replay(
        db_path: String,
        target_run_id: String,
        fork_step: Option<u64>,
        override_payload: Option<String>,
        max_budget_usd: f64,
        blocked_patterns: Option<Vec<String>>,
        allowed_paths: Option<Vec<String>>,
    ) -> PyResult<Self> {
        let run_id = models::RunId::new();
        let store = Arc::new(
            wal::WalStore::open(db_path)
                .map_err(|error| PyRuntimeError::new_err(error.to_string()))?,
        );
        let policy = guardrails::GuardrailPolicy {
            max_budget_usd,
            blocked_patterns: blocked_patterns.unwrap_or_default(),
            allowed_paths: allowed_paths.unwrap_or_default(),
        };
        let mode = engine::ExecutionMode::Replay {
            target_run_id,
            fork_step,
            override_payload,
        };
        let engine = engine::RewindEngine::new(store, policy, mode)
            .map_err(|error| PyRuntimeError::new_err(error.to_string()))?;
        Ok(Self {
            engine,
            run_id,
            next_step_index: AtomicU64::new(0),
        })
    }

    fn run_id(&self) -> &str {
        self.run_id.as_str()
    }

    fn flush(&self) -> PyResult<()> {
        self.engine
            .store()
            .flush()
            .map_err(|error| PyRuntimeError::new_err(error.to_string()))
    }

    fn next_step_index(&self) -> u64 {
        self.next_step_index.fetch_add(1, Ordering::Relaxed)
    }

    fn advance_step_index(&self, next_step_index: u64) {
        self.next_step_index
            .fetch_max(next_step_index, Ordering::Relaxed);
    }

    fn record_event(
        &self,
        step_index: u64,
        step_hash: &str,
        kind: &str,
        payload_json: &str,
        latency_us: u64,
        cost_usd: f64,
    ) -> PyResult<()> {
        if !cost_usd.is_finite() || cost_usd < 0.0 {
            return Err(PyValueError::new_err(
                "event cost must be finite and non-negative",
            ));
        }
        let kind = match kind {
            "llm_request" => models::StepKind::LlmRequest,
            "llm_response" => models::StepKind::LlmResponse,
            "tool_call" => models::StepKind::ToolCall,
            "tool_result" => models::StepKind::ToolResult,
            "guardrail_block" => models::StepKind::GuardrailBlock,
            _ => return Err(PyValueError::new_err(format!("unknown event kind: {kind}"))),
        };
        let timestamp_ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|error| PyRuntimeError::new_err(error.to_string()))?
            .as_nanos()
            .try_into()
            .map_err(|_| PyRuntimeError::new_err("timestamp exceeds supported range"))?;
        let event = models::TraceEvent {
            run_id: self.run_id.clone(),
            step_index: models::StepIndex(step_index),
            timestamp_ns,
            step_hash: models::StepHash(step_hash.to_owned()),
            kind,
            payload_json: payload_json.to_owned(),
            latency_us,
            cost_usd,
        };
        self.engine
            .store()
            .append(event)
            .map_err(|error| PyRuntimeError::new_err(error.to_string()))
    }

    fn check_replay(&self, step_index: u64, step_hash: &str) -> PyResult<Option<String>> {
        self.engine
            .intercept_step(step_index, step_hash)
            .map_err(|error| PyRuntimeError::new_err(error.to_string()))
    }

    fn check_tool_replay(&self, step_index: u64, step_hash: &str) -> PyResult<Option<String>> {
        self.engine
            .intercept_tool_call(step_index, step_hash)
            .map_err(|error| PyRuntimeError::new_err(error.to_string()))
    }

    fn check_budget(&self) -> PyResult<()> {
        self.engine
            .check_budget()
            .map_err(|error| PyValueError::new_err(error.to_string()))
    }

    fn check_guardrail(&self, tool_name: &str, args_json: &str) -> PyResult<bool> {
        self.engine
            .evaluate_tool_call(tool_name, args_json)
            .map(|()| true)
            .map_err(|error| PyValueError::new_err(error.to_string()))
    }

    fn add_spend(&self, amount_usd: f64) -> PyResult<f64> {
        self.engine
            .add_spend_usd(amount_usd)
            .map_err(|error| PyValueError::new_err(error.to_string()))
    }

    fn set_max_budget_usd(&mut self, max_budget_usd: f64) -> PyResult<()> {
        self.engine
            .set_max_budget_usd(max_budget_usd)
            .map_err(|error| PyValueError::new_err(error.to_string()))
    }
}

#[cfg(feature = "python-extension")]
#[pymodule(name = "_rewind_core")]
fn rewind_core(_py: Python<'_>, module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<PyRewindEngine>()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::models::{RunId, StepHash, StepIndex, StepKind, TraceEvent};
    use crate::wal::WalStore;
    use std::error::Error;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Arc;

    fn database_path(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!("rewind-{label}-{}.sqlite3", uuid::Uuid::now_v7()))
    }

    fn event(run_id: RunId, step_index: u64) -> TraceEvent {
        TraceEvent {
            run_id,
            step_index: StepIndex(step_index),
            timestamp_ns: 1_700_000_000_000_000_000 + step_index,
            step_hash: StepHash(format!("hash-{step_index}")),
            kind: StepKind::ToolCall,
            payload_json: format!(r#"{{"step":{step_index}}}"#),
            latency_us: 25,
            cost_usd: 0.001,
        }
    }

    #[test]
    fn event_round_trips_through_json_and_messagepack() -> Result<(), Box<dyn Error>> {
        let original = event(RunId::new(), 7);
        let json = serde_json::to_vec(&original)?;
        let from_json: TraceEvent = serde_json::from_slice(&json)?;
        assert_eq!(original, from_json);

        let messagepack = original.to_messagepack()?;
        let from_messagepack = TraceEvent::from_messagepack(&messagepack)?;
        assert_eq!(original, from_messagepack);
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_appends_are_committed_and_queryable() -> Result<(), Box<dyn Error>> {
        const THREADS: u64 = 8;
        const EVENTS_PER_THREAD: u64 = 50;

        let path = database_path("concurrent");
        let run_id = RunId::new();
        {
            let store = Arc::new(WalStore::open(&path)?);
            let mut workers = Vec::new();

            for worker_index in 0..THREADS {
                let store = Arc::clone(&store);
                let run_id = run_id.clone();
                workers.push(tokio::spawn(async move {
                    for offset in 0..EVENTS_PER_THREAD {
                        let step_index = worker_index * EVENTS_PER_THREAD + offset;
                        store
                            .append_async(event(run_id.clone(), step_index))
                            .await?;
                    }
                    Ok::<(), crate::models::RewindError>(())
                }));
            }

            for worker in workers {
                worker.await.map_err(|_| "writer task panicked")??;
            }
            store.flush()?;

            let events = store.get_run_events(run_id.as_str())?;
            assert_eq!(events.len(), (THREADS * EVENTS_PER_THREAD) as usize);
            assert!(events
                .windows(2)
                .all(|pair| pair[0].step_index < pair[1].step_index));

            let summaries = store.list_runs()?;
            assert_eq!(summaries.len(), 1);
            let summary = &summaries[0];
            assert_eq!(summary.run_id, run_id);
            assert_eq!(summary.step_count, THREADS * EVENTS_PER_THREAD);
            assert_eq!(summary.total_latency_us, THREADS * EVENTS_PER_THREAD * 25);
            assert!(
                (summary.total_cost_usd - THREADS as f64 * EVENTS_PER_THREAD as f64 * 0.001).abs()
                    < 1e-9
            );
            assert_eq!(summary.status, "active");
        }
        fs::remove_file(path)?;
        Ok(())
    }
}
