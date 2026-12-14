//! WebSocket messages shared by the MFChain pool and its workers.

use serde::{Deserialize, Serialize};

pub mod address;
pub mod pow;

pub const WORK_PATH: &str = "/v1/work";
pub const WORK_SUBPROTOCOL: &str = "mfc-work-v2";
pub const WORKER_HEADER: &str = "x-worker-name";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Template {
    pub best_hash: String,
    pub pre_hash: String,
    pub target: String,
    pub not_before: u64,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NonceRange {
    // Decimal strings preserve all 64 bits in JSON clients.
    pub start: String,
    pub end_inclusive: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", rename_all_fields = "camelCase")]
pub enum ServerMessage {
    Job {
        job_id: u64,
        block_height: u32,
        template: Template,
        nonce: NonceRange,
        share_target: String,
    },
    Idle,
    ShareResult {
        job_id: u64,
        nonce: String,
        outcome: ShareOutcome,
    },
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", rename_all_fields = "camelCase")]
pub enum WorkerMessage {
    NextRange { job_id: u64 },
    SubmitShare { job_id: u64, nonce: String },
    JobStats { job_id: u64, hashes: u64, elapsed_ms: u64 },
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case", rename_all_fields = "camelCase")]
pub enum ShareOutcome {
    Accepted { meets_network_target: bool },
    Rejected { reason: Rejection },
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Rejection {
    StaleJob,
    InvalidNonce,
    OutsideRange,
    LowDifficulty,
    Duplicate,
}
