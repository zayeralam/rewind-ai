use crate::guardrails::GuardrailPolicy;
use crate::models::{RewindError, StepKind};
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
    mode: Mutex<ExecutionMode>,
    replay_events: HashMap<u64, (String, String)>,
}

impl RewindEngine {
    pub fn new(
        store: Arc<WalStore>,
        guardrail_policy: GuardrailPolicy,
        mode: ExecutionMode,
    ) -> Result<Self, RewindError> {
        let replay_events = match &mode {
            ExecutionMode::Live => HashMap::new(),
            ExecutionMode::Replay { target_run_id, .. } => store
                .get_run_events(target_run_id)?
                .into_iter()
                .filter(|event| event.kind == StepKind::LlmResponse)
                .map(|event| {
                    let payload = response_payload(&event.payload_json);
                    (event.step_index.0, (event.step_hash.0, payload))
                })
                .collect(),
        };
        Ok(Self {
            store,
            guardrail_policy,
            spend_usd_bits: AtomicU64::new(0.0f64.to_bits()),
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
        let ExecutionMode::Replay {
            fork_step,
            override_payload,
            ..
        } = &*mode
        else {
            return Ok(None);
        };

        if *fork_step == Some(step_index) {
            let payload = override_payload.clone();
            *mode = ExecutionMode::Live;
            return Ok(payload);
        }

        if fork_step.is_none_or(|fork| step_index < fork) {
            if let Some((recorded_hash, recorded_response)) = self.replay_events.get(&step_index) {
                if recorded_hash == hash {
                    return Ok(Some(recorded_response.clone()));
                }
            }
        }
        Ok(None)
    }

    pub fn evaluate_tool_call(&self, tool_name: &str, args_json: &str) -> Result<(), RewindError> {
        self.guardrail_policy
            .evaluate_tool_call(tool_name, args_json, self.current_spend_usd())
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
            match self.spend_usd_bits.compare_exchange_weak(
                current,
                next_value.to_bits(),
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Ok(next_value),
                Err(actual) => current = actual,
            }
        }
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
            assert_eq!(engine.intercept_step(1, "mismatched-hash")?, None);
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
}
