//! Host capability and capacity information for comparing workspaces.

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostCapacity {
    pub sampled_at_ms: u64,
    pub operating_system: String,
    pub architecture: String,
    pub cpu_model: Option<String>,
    pub logical_cores: Option<usize>,
    pub physical_cores: Option<usize>,
    pub total_memory_bytes: Option<u64>,
    pub available_memory_bytes: Option<u64>,
    /// Percentage of total CPU time observed busy during the sample.
    pub cpu_busy_percent: Option<u8>,
    pub available_disk_bytes: Option<u64>,
    /// Absent when the platform's GPU inventory is unavailable.
    pub gpus: Option<Vec<HostGpu>>,
    /// This Core's delegated tasks are limited to built-in file tools.
    #[serde(default)]
    pub file_only_host_tasks: bool,
    pub tasks: Option<HostTaskLoad>,
    #[serde(default)]
    pub recent_tasks: Vec<HostTaskTiming>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostGpu {
    pub name: String,
    pub dedicated_memory_bytes: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostTaskLoad {
    pub running: usize,
    pub queued: usize,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostTaskTiming {
    pub task: String,
    pub execution_ms: u64,
    pub preparation_ms: u64,
    #[serde(default)]
    pub workspace_bytes: u64,
}
