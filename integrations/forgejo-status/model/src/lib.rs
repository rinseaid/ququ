//! Wire format shared by the status API and its WebAssembly client.
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TrainStatus {
    Building,
    Testing,
    Passed,
    Failed,
    Queued,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueItem {
    pub pull_request: u64,
    /// Waiting requests can be skipped. Only built cars have a position.
    pub position: Option<usize>,
    pub status: TrainStatus,
}
