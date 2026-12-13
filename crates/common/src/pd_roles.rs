//! CAS dynamic Prefill/Decode role weights and graceful `D -> P` drain state machine
//! (Phase 3 of the Agent-Adaptive Serving plan, stored at `/pd_roles/{deployment_id}`).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Default graceful drain timeout (seconds) when shifting a replica from Decode to Prefill.
pub const DEFAULT_PD_DRAIN_TIMEOUT_SECS: u64 = 30;

/// Canonical metadata key in `nebula-metad` for dynamic P/D role weights.
pub fn pd_roles_meta_key(deployment_id: &str) -> String {
    format!("/pd_roles/{}", deployment_id.trim())
}

/// Per-replica P/D routing weight and in-process drain state.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkerPdWeight {
    /// Relative Prefill dispatch weight (`0` = does not accept new Prefill legs).
    pub p_weight: u32,
    /// Relative Decode dispatch weight (`0` = does not accept new Decode legs).
    pub d_weight: u32,
    /// Set to `true` while a `D -> P` transition drains active Decode legs (zero restart).
    #[serde(default)]
    pub draining_decode: bool,
    /// Wall-clock timestamp (ms) when `D -> P` draining began.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drain_started_ms: Option<u64>,
}

impl WorkerPdWeight {
    pub const fn prefill_only() -> Self {
        Self {
            p_weight: 100,
            d_weight: 0,
            draining_decode: false,
            drain_started_ms: None,
        }
    }

    pub const fn decode_only() -> Self {
        Self {
            p_weight: 0,
            d_weight: 100,
            draining_decode: false,
            drain_started_ms: None,
        }
    }

    pub const fn mixed() -> Self {
        Self {
            p_weight: 100,
            d_weight: 100,
            draining_decode: false,
            drain_started_ms: None,
        }
    }

    #[inline]
    pub fn accepts_prefill(&self) -> bool {
        self.p_weight > 0 && !self.draining_decode
    }

    #[inline]
    pub fn accepts_decode(&self) -> bool {
        self.d_weight > 0 && !self.draining_decode
    }
}

/// Optimistic CAS error returned when a concurrent writer updated `/pd_roles/{deployment_id}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PdRoleCasError {
    RevisionMismatch { expected: u64, actual: u64 },
    InvalidSplit(String),
}

impl std::fmt::Display for PdRoleCasError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RevisionMismatch { expected, actual } => {
                write!(
                    f,
                    "pd_roles CAS revision mismatch: expected {expected}, actual {actual}"
                )
            }
            Self::InvalidSplit(msg) => write!(f, "invalid pd_roles split: {msg}"),
        }
    }
}

impl std::error::Error for PdRoleCasError {}

/// Outcome of a successful CAS role update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PdRoleTransition {
    pub new_epoch: u64,
    pub new_revision: u64,
    /// Replicas that transitioned `D -> P` and entered non-destructive decode drain.
    pub draining_decode_replicas: Vec<u32>,
    /// Replicas that transitioned `P -> D` immediately.
    pub promoted_decode_replicas: Vec<u32>,
}

/// Dynamic P/D role table for one deployment, replicated via CAS in `nebula-metad`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PdRoleTable {
    pub deployment_id: String,
    pub epoch: u64,
    pub revision: u64,
    #[serde(default = "default_drain_timeout_secs")]
    pub drain_timeout_secs: u64,
    /// When `true`, Router defers Decode replica selection until P starts its first chunk
    /// (`POST /internal/pd/select-decode`).
    #[serde(default)]
    pub late_decode: bool,
    pub worker_weights: BTreeMap<u32, WorkerPdWeight>,
    #[serde(default)]
    pub updated_at_ms: u64,
}

fn default_drain_timeout_secs() -> u64 {
    DEFAULT_PD_DRAIN_TIMEOUT_SECS
}

impl PdRoleTable {
    pub fn new(
        deployment_id: impl Into<String>,
        worker_weights: BTreeMap<u32, WorkerPdWeight>,
        late_decode: bool,
        now_ms: u64,
    ) -> Self {
        Self {
            deployment_id: deployment_id.into(),
            epoch: 1,
            revision: 1,
            drain_timeout_secs: DEFAULT_PD_DRAIN_TIMEOUT_SECS,
            late_decode,
            worker_weights,
            updated_at_ms: now_ms,
        }
    }

    /// Compare-And-Swap update of `worker_weights`. Rejects stale `expected_revision` and
    /// validates that at least one Prefill-capable and one Decode-capable replica remain.
    pub fn apply_cas(
        &mut self,
        expected_revision: u64,
        desired: BTreeMap<u32, WorkerPdWeight>,
        now_ms: u64,
    ) -> Result<PdRoleTransition, PdRoleCasError> {
        if self.revision != expected_revision {
            return Err(PdRoleCasError::RevisionMismatch {
                expected: expected_revision,
                actual: self.revision,
            });
        }
        if desired.is_empty() {
            return Err(PdRoleCasError::InvalidSplit(
                "worker_weights must not be empty".to_string(),
            ));
        }
        let has_p = desired.values().any(|w| w.p_weight > 0);
        let has_d = desired.values().any(|w| w.d_weight > 0);
        if !has_p || !has_d {
            return Err(PdRoleCasError::InvalidSplit(
                "split must keep at least one prefill-capable and one decode-capable replica"
                    .to_string(),
            ));
        }

        let mut next = BTreeMap::new();
        let mut draining_decode_replicas = Vec::new();
        let mut promoted_decode_replicas = Vec::new();

        for (rid, mut target) in desired {
            if let Some(prev) = self.worker_weights.get(&rid) {
                let d_to_p = prev.d_weight > 0 && target.d_weight == 0 && target.p_weight > 0;
                let p_to_d = prev.d_weight == 0 && target.d_weight > 0;
                if d_to_p {
                    target.draining_decode = true;
                    target.drain_started_ms = Some(now_ms);
                    draining_decode_replicas.push(rid);
                } else if p_to_d {
                    target.draining_decode = false;
                    target.drain_started_ms = None;
                    promoted_decode_replicas.push(rid);
                } else {
                    target.draining_decode = prev.draining_decode;
                    target.drain_started_ms = prev.drain_started_ms;
                }
            }
            next.insert(rid, target);
        }

        // Guard against a Prefill or Decode blackout during the non-destructive drain window:
        // replicas entering `draining_decode` cannot accept Prefill or Decode until drained.
        let has_active_p = next.values().any(|w| w.accepts_prefill());
        let has_active_d = next.values().any(|w| w.accepts_decode());
        if !has_active_p || !has_active_d {
            return Err(PdRoleCasError::InvalidSplit(
                "CAS transition would leave zero active prefill or decode replicas during drain window"
                    .to_string(),
            ));
        }

        self.worker_weights = next;
        self.epoch = self.epoch.saturating_add(1);
        self.revision = self.revision.saturating_add(1);
        self.updated_at_ms = now_ms;

        Ok(PdRoleTransition {
            new_epoch: self.epoch,
            new_revision: self.revision,
            draining_decode_replicas,
            promoted_decode_replicas,
        })
    }

    /// True when a draining `D -> P` replica has zero in-flight Decode legs OR has reached
    /// `drain_timeout_secs` (triggering graceful migration by the gateway).
    pub fn is_drain_complete(
        &self,
        replica_id: u32,
        inflight_decode_legs: u64,
        now_ms: u64,
    ) -> bool {
        let Some(w) = self.worker_weights.get(&replica_id) else {
            return true;
        };
        if !w.draining_decode {
            return true;
        }
        if inflight_decode_legs == 0 {
            return true;
        }
        let started = w.drain_started_ms.unwrap_or(self.updated_at_ms);
        now_ms.saturating_sub(started) >= self.drain_timeout_secs.saturating_mul(1_000)
    }

    /// Mark a draining `D -> P` replica ready to accept Prefill traffic once drained.
    pub fn finish_drain(&mut self, replica_id: u32, now_ms: u64) -> bool {
        let Some(w) = self.worker_weights.get_mut(&replica_id) else {
            return false;
        };
        if !w.draining_decode {
            return false;
        }
        w.draining_decode = false;
        w.drain_started_ms = None;
        self.revision = self.revision.saturating_add(1);
        self.updated_at_ms = now_ms;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cas_role_transition_enforces_revision_and_drains_d_to_p_without_restart() {
        let mut init = BTreeMap::new();
        init.insert(0, WorkerPdWeight::prefill_only());
        init.insert(1, WorkerPdWeight::decode_only());
        init.insert(2, WorkerPdWeight::decode_only());
        let mut tbl = PdRoleTable::new("dep-dsv41", init, true, 1_000);
        assert_eq!(pd_roles_meta_key("dep-dsv41"), "/pd_roles/dep-dsv41");

        // Stale revision must be rejected by CAS.
        let mut next = tbl.worker_weights.clone();
        next.insert(1, WorkerPdWeight::prefill_only());
        assert!(matches!(
            tbl.apply_cas(99, next.clone(), 2_000),
            Err(PdRoleCasError::RevisionMismatch {
                expected: 99,
                actual: 1
            })
        ));

        // Valid CAS shifting replica 1 from D -> P marks replica 1 draining_decode=true.
        let tr = tbl.apply_cas(1, next, 2_000).expect("cas ok");
        assert_eq!(tr.new_epoch, 2);
        assert_eq!(tr.new_revision, 2);
        assert_eq!(tr.draining_decode_replicas, vec![1]);
        let r1 = tbl.worker_weights[&1];
        assert!(r1.draining_decode);
        assert!(!r1.accepts_decode());
        assert!(
            !r1.accepts_prefill(),
            "must finish draining before accepting P"
        );

        // Still draining while inflight > 0 and below 30s timeout.
        assert!(!tbl.is_drain_complete(1, 3, 15_000));
        // Completes immediately once inflight drops to 0 OR after 30s timeout.
        assert!(tbl.is_drain_complete(1, 0, 15_000));
        assert!(tbl.is_drain_complete(1, 3, 32_000));

        assert!(tbl.finish_drain(1, 15_500));
        assert!(tbl.worker_weights[&1].accepts_prefill());
        assert!(!tbl.worker_weights[&1].accepts_decode());
    }

    #[test]
    fn cas_rejects_simultaneous_swap_that_would_leave_zero_active_prefill_during_drain() {
        let mut init = BTreeMap::new();
        init.insert(0, WorkerPdWeight::prefill_only());
        init.insert(1, WorkerPdWeight::decode_only());
        init.insert(2, WorkerPdWeight::decode_only());
        let mut tbl = PdRoleTable::new("dep-swap", init, true, 1_000);

        // Swapping sole P (0 -> D) and D (1 -> P) in one CAS would leave 0 active Prefill
        // replicas while replica 1 is draining decode -> must be rejected without mutating state.
        let mut unsafe_swap = BTreeMap::new();
        unsafe_swap.insert(0, WorkerPdWeight::decode_only());
        unsafe_swap.insert(1, WorkerPdWeight::prefill_only());
        unsafe_swap.insert(2, WorkerPdWeight::decode_only());
        assert!(matches!(
            tbl.apply_cas(1, unsafe_swap, 2_000),
            Err(PdRoleCasError::InvalidSplit(_))
        ));
        assert_eq!(tbl.revision, 1);
        assert!(tbl.worker_weights[&0].accepts_prefill());

        // Safe 2-step transition: promote 1 -> P (while 0 stays P), finish drain, then flip 0 -> D.
        let mut step1 = tbl.worker_weights.clone();
        step1.insert(1, WorkerPdWeight::prefill_only());
        let tr1 = tbl.apply_cas(1, step1, 2_000).expect("step1 ok");
        assert_eq!(tr1.draining_decode_replicas, vec![1]);
        assert!(tbl.finish_drain(1, 3_000));

        let mut step2 = tbl.worker_weights.clone();
        step2.insert(0, WorkerPdWeight::decode_only());
        let tr2 = tbl.apply_cas(tbl.revision, step2, 4_000).expect("step2 ok");
        assert_eq!(tr2.promoted_decode_replicas, vec![0]);
        assert!(tbl.worker_weights[&1].accepts_prefill());
        assert!(tbl.worker_weights[&0].accepts_decode());
    }
}
