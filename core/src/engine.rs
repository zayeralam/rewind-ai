use crate::guardrails::GuardrailPolicy;
use crate::models::{RewindError, StepKind, TraceEvent};
use crate::wal::WalStore;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExecutionMode {
    Live,
    Replay {
        target_run_id: String,
        fork_step: Option<u64>,
        override_payload: Option<String>,
    },
}

pub struct RewindEngine {
    store: Arc<WalStore>,
    pub guardrail_policy: GuardrailPolicy,
    spend_usd_bits: AtomicU64,
    max_budget_usd_bits: AtomicU64,
    mode: Mutex<ExecutionMode>,
    replay_events: HashMap<u64, ReplayEvent>,
}

enum ReplayEvent {
    LlmResponse {
        hash: String,
        response: String,
    },
    ToolCall {
        hash: String,
        result: Option<String>,
    },
}

impl RewindEngine {
    pub fn new(
        store: Arc<WalStore>,
        guardrail_policy: GuardrailPolicy,
        mode: ExecutionMode,
    ) -> Result<Self, RewindError> {
        let replay_events = match &mode {
            ExecutionMode::Live => HashMap::new(),
            ExecutionMode::Replay { target_run_id, .. } => {
                replay_events(store.get_run_events(target_run_id)?)
            }
        };
        let max_budget_usd = guardrail_policy.max_budget_usd;
        Ok(Self {
            store,
            guardrail_policy,
            spend_usd_bits: AtomicU64::new(0.0f64.to_bits()),
            max_budget_usd_bits: AtomicU64::new(max_budget_usd.to_bits()),
            mode: Mutex::new(mode),
            replay_events,
        })
    }

    pub fn compute_step_hash(model: &str, prompt: &str, params_json: &str) -> String {
        let mut digest = Sha256::new();
        for value in [model, prompt, params_json] {
            digest.update((value.len() as u64).to_be_bytes());
            digest.update(value.as_bytes());
        }
        hex::encode(digest.finalize())
    }

    pub fn intercept_step(
        &self,
        step_index: u64,
        hash: &str,
    ) -> Result<Option<String>, RewindError> {
        let mut mode = self.mode.lock().map_err(|_| RewindError::Synchronization)?;
        let ExecutionMode::Replay { fork_step, .. } = &*mode else {
            return Ok(None);
        };

        if *fork_step == Some(step_index) {
            let payload = match &*mode {
                ExecutionMode::Replay {
                    override_payload, ..
                } => override_payload.clone(),
                ExecutionMode::Live => None,
            };
            *mode = ExecutionMode::Live;
            return Ok(payload);
        }

        if fork_step.is_some_and(|fork| step_index > fork) {
            return Err(RewindError::ReplayMismatch {
                step_index,
                expected: format!("fork at step {}", fork_step.unwrap()),
                actual: format!("step hash {hash}"),
            });
        }

        match self.replay_events.get(&step_index) {
            Some(ReplayEvent::LlmResponse {
                hash: recorded_hash,
                response,
            }) if recorded_hash == hash => Ok(Some(response.clone())),
            Some(event) => Err(replay_mismatch(step_index, hash, event)),
            None => Err(RewindError::ReplayMismatch {
                step_index,
                expected: "a recorded LLM response".to_owned(),
                actual: format!("step hash {hash}"),
            }),
        }
    }

    pub fn intercept_tool_call(
        &self,
        step_index: u64,
        hash: &str,
    ) -> Result<Option<String>, RewindError> {
        let mut mode = self.mode.lock().map_err(|_| RewindError::Synchronization)?;
        let ExecutionMode::Replay { fork_step, .. } = &*mode else {
            return Ok(None);
        };
        if *fork_step == Some(step_index) {
            let payload = match &*mode {
                ExecutionMode::Replay {
                    override_payload, ..
                } => override_payload.as_ref().map(|payload| {
                    serde_json::json!({
                        "__rewind_fork_override": true,
                        "payload": serde_json::from_str::<serde_json::Value>(payload)
                            .unwrap_or_else(|_| serde_json::Value::String(payload.clone())),
                    })
                    .to_string()
                }),
                ExecutionMode::Live => None,
            };
            *mode = ExecutionMode::Live;
            return Ok(payload);
        }
        if fork_step.is_some_and(|fork| step_index > fork) {
            return Err(RewindError::ReplayMismatch {
                step_index,
                expected: format!("fork at step {}", fork_step.unwrap()),
                actual: format!("tool hash {hash}"),
            });
        }
        match self.replay_events.get(&step_index) {
            Some(ReplayEvent::ToolCall {
                hash: recorded_hash,
                result: Some(result),
            }) if recorded_hash == hash => Ok(Some(result.clone())),
            Some(event) => Err(replay_mismatch(step_index, hash, event)),
            None => Err(RewindError::ReplayMismatch {
                step_index,
                expected: "a recorded tool call".to_owned(),
                actual: format!("tool hash {hash}"),
            }),
        }
    }

    pub fn evaluate_tool_call(&self, tool_name: &str, args_json: &str) -> Result<(), RewindError> {
        let mut policy = self.guardrail_policy.clone();
        policy.max_budget_usd = self.max_budget_usd();
        policy.evaluate_tool_call(tool_name, args_json, self.current_spend_usd())
    }

    pub fn current_spend_usd(&self) -> f64 {
        f64::from_bits(self.spend_usd_bits.load(Ordering::Relaxed))
    }

    pub fn add_spend_usd(&self, amount_usd: f64) -> Result<f64, RewindError> {
        if !amount_usd.is_finite() || amount_usd < 0.0 {
            return Err(RewindError::InvalidCost);
        }
        let mut current = self.spend_usd_bits.load(Ordering::Relaxed);
        loop {
            let current_value = f64::from_bits(current);
            let next_value = current_value + amount_usd;
            if !next_value.is_finite() {
                return Err(RewindError::InvalidCost);
            }
            let max_budget_usd = self.max_budget_usd();
            match self.spend_usd_bits.compare_exchange_weak(
                current,
                next_value.to_bits(),
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) if next_value > max_budget_usd => {
                    return Err(RewindError::BudgetExceeded {
                        current_spend_usd: current_value,
                        attempted_cost_usd: amount_usd,
                        max_budget_usd,
                    })
                }
                Ok(_) => return Ok(next_value),
                Err(actual) => current = actual,
            }
        }
    }

    pub fn check_budget(&self) -> Result<(), RewindError> {
        let current_spend_usd = self.current_spend_usd();
        let max_budget_usd = self.max_budget_usd();
        if current_spend_usd >= max_budget_usd {
            return Err(RewindError::BudgetExceeded {
                current_spend_usd,
                attempted_cost_usd: 0.0,
                max_budget_usd,
            });
        }
        Ok(())
    }

    pub fn set_max_budget_usd(&self, max_budget_usd: f64) -> Result<(), RewindError> {
        if !max_budget_usd.is_finite() || max_budget_usd < 0.0 {
            return Err(RewindError::InvalidCost);
        }
        self.max_budget_usd_bits
            .store(max_budget_usd.to_bits(), Ordering::Relaxed);
        Ok(())
    }

    pub fn max_budget_usd(&self) -> f64 {
        f64::from_bits(self.max_budget_usd_bits.load(Ordering::Relaxed))
    }

    pub fn execution_mode(&self) -> Result<ExecutionMode, RewindError> {
        self.mode
            .lock()
            .map(|mode| mode.clone())
            .map_err(|_| RewindError::Synchronization)
    }

    pub fn store(&self) -> &Arc<WalStore> {
        &self.store
    }
}

fn replay_events(events: Vec<TraceEvent>) -> HashMap<u64, ReplayEvent> {
    let mut replay = HashMap::new();
    let events_by_index: HashMap<_, _> = events
        .iter()
        .map(|event| (event.step_index.0, event.clone()))
        .collect();
    for event in events {
        match event.kind {
            StepKind::LlmResponse => {
                replay.insert(
                    event.step_index.0,
                    ReplayEvent::LlmResponse {
                        hash: event.step_hash.0,
                        response: response_payload(&event.payload_json),
                    },
                );
            }
            StepKind::ToolCall => {
                let linked_result = events_by_index.values().find(|result| {
                    result.kind == StepKind::ToolResult
                        && result.step_hash == event.step_hash
                        && serde_json::from_str::<serde_json::Value>(&result.payload_json)
                            .ok()
                            .and_then(|payload| {
                                payload
                                    .get("_rewind_call_step_index")
                                    .and_then(serde_json::Value::as_u64)
                            })
                            == Some(event.step_index.0)
                });
                let result = linked_result
                    .or_else(|| {
                        event
                            .step_index
                            .0
                            .checked_add(1)
                            .and_then(|index| events_by_index.get(&index))
                            .filter(|result| result.kind == StepKind::ToolResult)
                    })
                    .map(|result| result.payload_json.clone());
                replay.insert(
                    event.step_index.0,
                    ReplayEvent::ToolCall {
                        hash: event.step_hash.0,
                        result,
                    },
                );
            }
            _ => {}
        }
    }
    replay
}

fn replay_mismatch(step_index: u64, hash: &str, event: &ReplayEvent) -> RewindError {
    let expected = match event {
        ReplayEvent::LlmResponse { hash, .. } => format!("LLM response hash {hash}"),
        ReplayEvent::ToolCall { hash, result } => {
            let result_state = if result.is_some() {
                "with recorded result"
            } else {
                "without recorded result"
            };
            format!("tool call hash {hash} {result_state}")
        }
    };
    RewindError::ReplayMismatch {
        step_index,
        expected,
        actual: format!("step hash {hash}"),
    }
}

fn response_payload(payload_json: &str) -> String {
    match serde_json::from_str::<serde_json::Value>(payload_json) {
        Ok(serde_json::Value::Object(object)) => object
            .get("response")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| payload_json.to_owned()),
        _ => payload_json.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::{ExecutionMode, RewindEngine};
    use crate::guardrails::GuardrailPolicy;
    use crate::models::{RunId, StepHash, StepIndex, StepKind, TraceEvent};
    use crate::wal::WalStore;
    use std::error::Error;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Arc;

    fn database_path() -> PathBuf {
        std::env::temp_dir().join(format!("rewind-replay-{}.sqlite3", uuid::Uuid::now_v7()))
    }

    fn response_event(run_id: RunId, step_index: u64, hash: &str, response: &str) -> TraceEvent {
        TraceEvent {
            run_id,
            step_index: StepIndex(step_index),
            timestamp_ns: 1_700_000_000_000_000_000 + step_index,
            step_hash: StepHash(hash.to_owned()),
            kind: StepKind::LlmResponse,
            payload_json: serde_json::json!({ "response": response }).to_string(),
            latency_us: 100,
            cost_usd: 0.01,
        }
    }

    #[tokio::test]
    async fn replays_prefix_forks_with_override_then_runs_live() -> Result<(), Box<dyn Error>> {
        let path = database_path();
        let run_id = RunId::new();
        let hash_0 = RewindEngine::compute_step_hash("model", "prompt 0", "{}");
        let hash_1 = RewindEngine::compute_step_hash("model", "prompt 1", "{}");
        let hash_2 = RewindEngine::compute_step_hash("model", "prompt 2", "{}");

        {
            let store = Arc::new(WalStore::open(&path)?);
            store
                .append_async(response_event(
                    run_id.clone(),
                    0,
                    &hash_0,
                    "recorded step 0",
                ))
                .await?;
            store
                .append_async(response_event(
                    run_id.clone(),
                    1,
                    &hash_1,
                    "recorded step 1",
                ))
                .await?;
            store
                .append_async(response_event(
                    run_id.clone(),
                    2,
                    &hash_2,
                    r#"{"error":"step 2 failed"}"#,
                ))
                .await?;
            store.flush()?;

            let engine = RewindEngine::new(
                Arc::clone(&store),
                GuardrailPolicy {
                    max_budget_usd: 1.0,
                    blocked_patterns: Vec::new(),
                    allowed_paths: Vec::new(),
                },
                ExecutionMode::Replay {
                    target_run_id: run_id.0,
                    fork_step: Some(2),
                    override_payload: Some(r#"{"retry":"succeeded"}"#.to_owned()),
                },
            )?;

            assert_eq!(
                engine.intercept_step(0, &hash_0)?,
                Some("recorded step 0".to_owned())
            );
            assert_eq!(
                engine.intercept_step(1, &hash_1)?,
                Some("recorded step 1".to_owned())
            );
            assert!(matches!(
                engine.intercept_step(1, "mismatched-hash"),
                Err(crate::models::RewindError::ReplayMismatch { .. })
            ));
            assert_eq!(
                engine.intercept_step(2, &hash_2)?,
                Some(r#"{"retry":"succeeded"}"#.to_owned())
            );
            assert_eq!(engine.execution_mode()?, ExecutionMode::Live);
            assert_eq!(engine.intercept_step(3, "new-live-step")?, None);
        }

        fs::remove_file(path)?;
        Ok(())
    }

    #[test]
    fn step_hash_is_stable_and_input_sensitive() {
        let first = RewindEngine::compute_step_hash("model", "prompt", "{}");
        assert_eq!(
            first,
            RewindEngine::compute_step_hash("model", "prompt", "{}")
        );
        assert_ne!(
            first,
            RewindEngine::compute_step_hash("model", "different", "{}")
        );
    }

    #[test]
    fn tool_results_are_replayed_and_mismatches_fail_closed() -> Result<(), Box<dyn Error>> {
        let path = database_path();
        let run_id = RunId::new();
        let tool_hash = RewindEngine::compute_step_hash("tool", r#"{"args":[],"kwargs":{}}"#, "{}");
        {
            let store = Arc::new(WalStore::open(&path)?);
            let mut call = response_event(
                run_id.clone(),
                0,
                &tool_hash,
                r#"{"tool":"tool","args":[],"kwargs":{}}"#,
            );
            call.kind = StepKind::ToolCall;
            store.append(call)?;
            store.append(response_event(
                run_id.clone(),
                1,
                "nested-llm",
                r#"{"response":"nested"}"#,
            ))?;
            let mut result = response_event(
                run_id.clone(),
                2,
                &tool_hash,
                r#"{"output":"cached","_rewind_call_step_index":0,"_rewind_result_step_index":2}"#,
            );
            result.kind = StepKind::ToolResult;
            result.payload_json =
                r#"{"output":"cached","_rewind_call_step_index":0,"_rewind_result_step_index":2}"#
                    .to_owned();
            store.append(result)?;
            store.flush()?;

            let engine = RewindEngine::new(
                Arc::clone(&store),
                GuardrailPolicy {
                    max_budget_usd: 1.0,
                    blocked_patterns: Vec::new(),
                    allowed_paths: Vec::new(),
                },
                ExecutionMode::Replay {
                    target_run_id: run_id.0,
                    fork_step: None,
                    override_payload: None,
                },
            )?;
            assert_eq!(
                engine.intercept_tool_call(0, &tool_hash)?,
                Some(r#"{"output":"cached","_rewind_call_step_index":0,"_rewind_result_step_index":2}"#.to_owned())
            );
            assert!(matches!(
                engine.intercept_tool_call(0, "different"),
                Err(crate::models::RewindError::ReplayMismatch { .. })
            ));
        }
        fs::remove_file(path)?;
        Ok(())
    }

    #[test]
    fn spending_is_atomic_and_budget_exceedance_is_reported() {
        let path = database_path();
        let store = Arc::new(WalStore::open(&path).unwrap());
        let engine = RewindEngine::new(
            store,
            GuardrailPolicy {
                max_budget_usd: 0.05,
                blocked_patterns: Vec::new(),
                allowed_paths: Vec::new(),
            },
            ExecutionMode::Live,
        )
        .unwrap();
        assert!(matches!(
            engine.add_spend_usd(0.06),
            Err(crate::models::RewindError::BudgetExceeded { .. })
        ));
        assert_eq!(engine.current_spend_usd(), 0.06);
        assert!(matches!(
            engine.check_budget(),
            Err(crate::models::RewindError::BudgetExceeded { .. })
        ));
        drop(engine);
        let _ = fs::remove_file(path);
    }
}
