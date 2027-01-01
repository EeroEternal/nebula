//! Read-only capacity planning snapshot for XEngine deployments.

use serde::{Deserialize, Serialize};

use crate::endpoint::{EndpointInfo, EndpointStats, EndpointStatus};
use crate::model_deployment::{DesiredState, ModelDeployment};
use crate::node_status::NodeStatus;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ModelCapacityRow {
    pub model_uid: String,
    pub desired_state: String,
    pub desired_replicas: u32,
    pub ready_replicas: u32,
    pub unhealthy_replicas: u32,
    pub pending_total: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avg_kv_usage: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_kv_allocatable_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_sequence_slots_free: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_kv_pages_evictable: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_dram_kv_blocks_occupied: Option<u64>,
    pub replica_gap: i32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hints: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CapacitySnapshot {
    pub models: Vec<ModelCapacityRow>,
    pub gpu_total: u32,
    pub gpu_free: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hints: Vec<String>,
    pub evaluated_at_ms: u64,
}

pub fn build_capacity_snapshot(
    deployments: &[ModelDeployment],
    endpoints: &[EndpointInfo],
    stats: &[EndpointStats],
    _nodes: &[NodeStatus],
    gpu_total: u32,
    gpu_free: u32,
    now_ms: u64,
) -> CapacitySnapshot {
    let mut models = Vec::new();
    let mut cluster_hints = Vec::new();

    for dep in deployments {
        let eps: Vec<&EndpointInfo> = endpoints
            .iter()
            .filter(|e| e.model_uid == dep.model_uid)
            .collect();
        let ready = eps
            .iter()
            .filter(|e| e.status == EndpointStatus::Ready)
            .count() as u32;
        let unhealthy = eps
            .iter()
            .filter(|e| matches!(e.status, EndpointStatus::Unhealthy | EndpointStatus::Failed))
            .count() as u32;

        let model_stats: Vec<&EndpointStats> = stats
            .iter()
            .filter(|s| s.model_uid == dep.model_uid)
            .collect();
        let pending_total: u64 = model_stats.iter().filter_map(|s| s.pending_requests).sum();
        let kv_vals: Vec<f64> = model_stats
            .iter()
            .filter_map(|s| s.kv_cache_usage)
            .collect();
        let avg_kv_usage = if kv_vals.is_empty() {
            None
        } else {
            Some(kv_vals.iter().sum::<f64>() / kv_vals.len() as f64)
        };

        let desired_state = match dep.desired_state {
            DesiredState::Running => "running",
            DesiredState::Stopped => "stopped",
        };
        let replica_gap = if dep.desired_state == DesiredState::Running {
            dep.replicas as i32 - ready as i32
        } else {
            0
        };

        let mut hints = Vec::new();
        if dep.desired_state == DesiredState::Running && replica_gap > 0 {
            hints.push(format!(
                "replica_gap={replica_gap}: desired {} ready {ready}; scheduler may still be placing or nodes lack free GPUs",
                dep.replicas
            ));
        }
        if unhealthy > 0 {
            hints.push(format!(
                "unhealthy_replicas={unhealthy}: inspect /endpoints and node health before adding load"
            ));
        }
        if pending_total >= 8 {
            hints.push(format!(
                "pending_total={pending_total}: queue pressure — consider more replicas only if GPUs are free"
            ));
        }
        if let Some(kv) = avg_kv_usage {
            if kv >= 0.85 {
                hints.push(format!(
                    "avg_kv_usage={kv:.2}: KV near saturation — capacity tight even if replica count matches"
                ));
            }
        }
        let preemptions_total: u64 = model_stats
            .iter()
            .filter_map(|s| s.num_preemptions_total)
            .sum();
        if preemptions_total > 0 {
            hints.push(format!(
                "kv_preemptions_detected: preemptions_total={preemptions_total} — consider adding replicas or lowering max_num_seqs"
            ));
        }

        let sum_opt = |f: fn(&crate::endpoint::WorkloadSnapshot) -> Option<u64>| -> Option<u64> {
            let vals: Vec<u64> = model_stats
                .iter()
                .filter_map(|s| s.workload.as_ref().and_then(f))
                .collect();
            (!vals.is_empty()).then(|| vals.into_iter().fold(0u64, u64::saturating_add))
        };
        let total_kv_allocatable_tokens = sum_opt(|w| w.kv_allocatable_tokens);
        let total_sequence_slots_free = sum_opt(|w| w.sequence_slots_free);
        let total_kv_pages_evictable = sum_opt(|w| w.kv_pages_evictable);
        let total_dram_kv_blocks_occupied = sum_opt(|w| w.dram_kv_blocks_occupied);
        let total_restore_errors = sum_opt(|w| w.kv_restore_errors_total).unwrap_or(0);
        if total_sequence_slots_free == Some(0) {
            hints.push(
                "sequence_slots_exhausted: total_sequence_slots_free=0 — new sequences will queue even if KV usage appears low".into(),
            );
        }
        if total_kv_allocatable_tokens == Some(0) {
            hints.push(
                "kv_allocatable_tokens_exhausted: total_kv_allocatable_tokens=0 — cold requests cannot be admitted without eviction or more replicas".into(),
            );
        }
        if total_restore_errors > 0 {
            hints.push(format!(
                "kv_restore_errors_detected: total_restore_errors={total_restore_errors} — inspect DRAM/Shared L2 backend health"
            ));
        }

        models.push(ModelCapacityRow {
            model_uid: dep.model_uid.clone(),
            desired_state: desired_state.into(),
            desired_replicas: dep.replicas,
            ready_replicas: ready,
            unhealthy_replicas: unhealthy,
            pending_total,
            avg_kv_usage,
            total_kv_allocatable_tokens,
            total_sequence_slots_free,
            total_kv_pages_evictable,
            total_dram_kv_blocks_occupied,
            replica_gap,
            hints,
        });
    }

    if gpu_total == 0 {
        cluster_hints.push("no GPUs reported by any node".into());
    } else if gpu_free == 0 && models.iter().any(|m| m.replica_gap > 0) {
        cluster_hints.push(
            "gpu_free=0 while models have replica_gap > 0: add GPUs or scale down other models"
                .into(),
        );
    }

    CapacitySnapshot {
        models,
        gpu_total,
        gpu_free,
        hints: cluster_hints,
        evaluated_at_ms: now_ms,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dep(uid: &str, replicas: u32) -> ModelDeployment {
        ModelDeployment {
            model_uid: uid.into(),
            desired_state: DesiredState::Running,
            replicas,
            min_replicas: None,
            max_replicas: None,
            node_affinity: None,
            gpu_affinity: None,
            replica_specs: None,
            config_overrides: None,
            image_id: None,
            allowed_pools: None,
            image_override_reason: None,
            compat_rule_ids: vec![],
            version: 1,
            updated_at_ms: 0,
        }
    }

    #[test]
    fn reports_replica_gap_and_no_gpu_hint() {
        let snap = build_capacity_snapshot(&[dep("m1", 2)], &[], &[], &[], 2, 0, 100);
        assert_eq!(snap.models[0].replica_gap, 2);
        assert!(snap.hints.iter().any(|h| h.contains("gpu_free=0")));
    }

    #[test]
    fn pending_and_kv_hints() {
        let stats = vec![EndpointStats {
            model_uid: "m1".into(),
            replica_id: 0,
            last_updated_ms: 100,
            pending_requests: Some(12),
            load_observation: crate::endpoint::LoadObservation::Fresh,
            waiting_requests: Some(10),
            running_requests: Some(2),
            prefix_cache_hit_rate: None,
            prompt_cache_hit_rate: None,
            kv_cache_usage: Some(0.92),
            prefix_cache_queries_total: None,
            num_preemptions_total: None,
            workload: None,
        }];
        let snap = build_capacity_snapshot(&[dep("m1", 1)], &[], &stats, &[], 1, 0, 100);
        assert!(snap.models[0]
            .hints
            .iter()
            .any(|h| h.contains("pending_total=12")));
        assert!(snap.models[0]
            .hints
            .iter()
            .any(|h| h.contains("avg_kv_usage=0.92")));
    }

    #[test]
    fn capacity_snapshot_surfaces_slot_exhaustion_and_restore_errors() {
        let wl = crate::endpoint::WorkloadSnapshot {
            kv_allocatable_tokens: Some(32768),
            sequence_slots_free: Some(0),
            kv_pages_evictable: Some(120),
            dram_kv_blocks_occupied: Some(42),
            kv_restore_errors_total: Some(2),
            ..Default::default()
        };
        let stats = vec![EndpointStats {
            model_uid: "m1".into(),
            replica_id: 0,
            last_updated_ms: 100,
            pending_requests: Some(2),
            load_observation: crate::endpoint::LoadObservation::Fresh,
            waiting_requests: Some(0),
            running_requests: Some(2),
            prefix_cache_hit_rate: None,
            prompt_cache_hit_rate: None,
            kv_cache_usage: Some(0.35),
            prefix_cache_queries_total: None,
            num_preemptions_total: None,
            workload: Some(wl),
        }];
        let snap = build_capacity_snapshot(&[dep("m1", 1)], &[], &stats, &[], 1, 0, 100);
        let row = &snap.models[0];
        assert_eq!(row.total_kv_allocatable_tokens, Some(32768));
        assert_eq!(row.total_sequence_slots_free, Some(0));
        assert_eq!(row.total_kv_pages_evictable, Some(120));
        assert_eq!(row.total_dram_kv_blocks_occupied, Some(42));
        assert!(row
            .hints
            .iter()
            .any(|h| h.contains("sequence_slots_exhausted")));
        assert!(row
            .hints
            .iter()
            .any(|h| h.contains("kv_restore_errors_detected")));
    }
}
