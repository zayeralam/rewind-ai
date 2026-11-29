use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub struct RunId(pub String);

impl RunId {
    pub fn new() -> Self {
        Self(uuid::Uuid::now_v7().to_string())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for RunId {
    fn default() -> Self {
        Self::new()
    }
}

impl From<String> for RunId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for RunId {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct StepIndex(pub u64);

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub struct StepHash(pub String);

impl StepHash {
    pub fn from_payload(payload: &[u8]) -> Self {
        Self(hex::encode(Sha256::digest(payload)))
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum StepKind {
    LlmRequest,
    LlmResponse,
    ToolCall,
    ToolResult,
    GuardrailBlock,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TraceEvent {
    pub run_id: RunId,
    pub step_index: StepIndex,
    pub timestamp_ns: u64,
    pub step_hash: StepHash,
    pub kind: StepKind,
    pub payload_json: String,
    pub latency_us: u64,
    pub cost_usd: f64,
}

impl TraceEvent {
    pub fn to_messagepack(&self) -> Result<Vec<u8>, RewindError> {
        rmp_serde::to_vec(self).map_err(RewindError::MessagePackEncode)
    }

    pub fn from_messagepack(bytes: &[u8]) -> Result<Self, RewindError> {
        rmp_serde::from_slice(bytes).map_err(RewindError::MessagePackDecode)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunSummary {
    pub run_id: RunId,
    pub step_count: u64,
    pub total_latency_us: u64,
    pub total_cost_usd: f64,
    pub status: String,
}

#[derive(Debug, Error)]
pub enum RewindError {
    #[error("SQLite operation failed: {0}")]
    Database(#[from] rusqlite::Error),
    #[error("serialization failed: {0}")]
    Serialization(#[from] serde_json::Error),
    #[error("MessagePack encoding failed: {0}")]
    MessagePackEncode(#[source] rmp_serde::encode::Error),
    #[error("MessagePack decoding failed: {0}")]
    MessagePackDecode(#[source] rmp_serde::decode::Error),
    #[error("WAL worker channel is closed")]
    ChannelClosed,
    #[error("WAL worker failed: {0}")]
    Worker(String),
    #[error("integer value {value} cannot be represented by SQLite")]
    IntegerOutOfRange { value: u64 },
    #[error("event cost must be a finite, non-negative number")]
    InvalidCost,
    #[error("invalid --override JSON: {0}")]
    InvalidOverride(String),
    #[error(
        "budget exceeded: current spend ${current_spend_usd:.8}, additional cost ${attempted_cost_usd:.8}, maximum ${max_budget_usd:.8}"
    )]
    BudgetExceeded {
        current_spend_usd: f64,
        attempted_cost_usd: f64,
        max_budget_usd: f64,
    },
    #[error("replay mismatch at step {step_index}: expected {expected}, received {actual}")]
    ReplayMismatch {
        step_index: u64,
        expected: String,
        actual: String,
    },
    #[error("guardrail denied the operation: {0}")]
    GuardrailDenied(String),
    #[error("synchronization primitive was poisoned")]
    Synchronization,
}
