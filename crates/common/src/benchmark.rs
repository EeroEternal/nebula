//! Canary release domain types for `/platform/v1/canaries`.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum CanaryState {
    Pending,
    Running,
    Promoting,
    RolledBack,
    Completed,
    Failed,
}

/// Canary release record persisted in MetaStore under `/canaries/{canary_id}`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CanaryRelease {
    pub canary_id: String,
    pub model_uid: String,
    pub stable_image_id: Option<String>,
    pub candidate_image_id: String,
    #[serde(default)]
    pub traffic_weight_percent: u32,
    pub state: CanaryState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slo_breach: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollback_reason: Option<String>,
    #[serde(default)]
    pub created_at_ms: u64,
    #[serde(default)]
    pub updated_at_ms: u64,
}
