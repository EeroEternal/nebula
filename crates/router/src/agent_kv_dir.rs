//! Agent branch KV directory: tracks active multi-turn Agent branches, detects
//! context compaction ($\pi_{\text{old}} \not\preceq \pi_{\text{new}}$), and produces
//! targeted `branch_acquire` / `branch_release` retention deltas for `xengine`'s
//! `POST /admin/kv/retention` endpoint.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};

use dashmap::DashMap;

/// Default TTL for an active Agent branch lease before automatic reaping (5 minutes).
pub const DEFAULT_AGENT_BRANCH_TTL_MS: u64 = 300_000;
/// Maximum number of concurrent Agent branches tracked in memory.
const MAX_TRACKED_BRANCHES: usize = 16_384;

#[derive(Debug, Clone)]
struct BranchEntry {
    version: u64,
    last_hashes: Vec<u64>,
    holder_endpoint: String,
    expires_at_ms: u64,
}

/// Retention control directive generated when an Agent branch advances, compacts, or finishes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchRetentionDirective {
    pub endpoint_base_url: String,
    pub branch_key: String,
    pub block_hashes: Vec<u64>,
    pub ttl_ms: u64,
}

/// Outcome of observing one turn for an Agent branch.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BranchTransition {
    pub branch_key: String,
    pub version: u64,
    pub compacted: bool,
    pub finished: bool,
    /// Stale blocks ($\pi_{\text{old}} \setminus \pi_{\text{new}}$, or all blocks on finish)
    /// to release (`R -> 0`) on the previous holding replica.
    pub release: Option<BranchRetentionDirective>,
    /// Live blocks ($\pi_{\text{new}}$) to acquire/refresh on the target replica.
    pub acquire: Option<BranchRetentionDirective>,
}

/// Lock-free Agent branch directory with compaction auto-detection and TTL reaping.
pub struct AgentBranchDir {
    branches: DashMap<String, BranchEntry>,
    ttl_ms: u64,
    compactions_total: AtomicU64,
    releases_total: AtomicU64,
    acquires_total: AtomicU64,
}

impl Default for AgentBranchDir {
    fn default() -> Self {
        Self::new(DEFAULT_AGENT_BRANCH_TTL_MS)
    }
}

impl AgentBranchDir {
    pub fn new(ttl_ms: u64) -> Self {
        Self {
            branches: DashMap::new(),
            ttl_ms: ttl_ms.max(1_000),
            compactions_total: AtomicU64::new(0),
            releases_total: AtomicU64::new(0),
            acquires_total: AtomicU64::new(0),
        }
    }

    pub fn from_env() -> Self {
        let ttl_ms = std::env::var("NEBULA_AGENT_BRANCH_TTL_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|&v| v >= 1_000)
            .unwrap_or(DEFAULT_AGENT_BRANCH_TTL_MS);
        Self::new(ttl_ms)
    }

    pub fn ttl_ms(&self) -> u64 {
        self.ttl_ms
    }

    pub fn active_branches(&self) -> usize {
        self.branches.len()
    }

    pub fn compactions_total(&self) -> u64 {
        self.compactions_total.load(Ordering::Relaxed)
    }

    pub fn releases_total(&self) -> u64 {
        self.releases_total.load(Ordering::Relaxed)
    }

    pub fn acquires_total(&self) -> u64 {
        self.acquires_total.load(Ordering::Relaxed)
    }

    /// Canonical tenant-scoped branch identifier: `{tenant}:{session}:{branch}`.
    pub fn branch_key(
        tenant_id: Option<&str>,
        session_id: &str,
        branch_id: Option<&str>,
    ) -> String {
        let t = tenant_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("_");
        let s = session_id.trim();
        let b = branch_id
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .unwrap_or("main");
        format!("{t}:{s}:{b}")
    }

    /// Reap expired branch leases and return release directives for their holding replicas.
    pub fn reap_expired(&self, now_ms: u64) -> Vec<BranchRetentionDirective> {
        let expired_keys: Vec<String> = self
            .branches
            .iter()
            .filter(|e| e.value().expires_at_ms <= now_ms)
            .map(|e| e.key().clone())
            .collect();
        let mut out = Vec::new();
        for key in expired_keys {
            if let Some((_, entry)) = self.branches.remove(&key) {
                if !entry.last_hashes.is_empty() {
                    self.releases_total.fetch_add(1, Ordering::Relaxed);
                    out.push(BranchRetentionDirective {
                        endpoint_base_url: entry.holder_endpoint,
                        branch_key: key,
                        block_hashes: entry.last_hashes,
                        ttl_ms: 0,
                    });
                }
            }
        }
        out
    }

    /// Observe one turn of `(tenant_id, session_id, branch_id)` routed to `target_endpoint`
    /// with external 64-bit prefix block hashes `new_hashes`.
    #[allow(clippy::too_many_arguments)]
    pub fn observe_turn(
        &self,
        tenant_id: Option<&str>,
        session_id: &str,
        branch_id: Option<&str>,
        branch_finish: bool,
        target_endpoint: &str,
        new_hashes: &[u64],
        now_ms: u64,
    ) -> BranchTransition {
        let key = Self::branch_key(tenant_id, session_id, branch_id);
        let endpoint = target_endpoint.trim_end_matches('/').to_string();

        if branch_finish {
            let release = self.branches.remove(&key).and_then(|(_, old)| {
                if old.last_hashes.is_empty() {
                    None
                } else {
                    self.releases_total.fetch_add(1, Ordering::Relaxed);
                    Some(BranchRetentionDirective {
                        endpoint_base_url: old.holder_endpoint,
                        branch_key: key.clone(),
                        block_hashes: old.last_hashes,
                        ttl_ms: 0,
                    })
                }
            });
            return BranchTransition {
                branch_key: key,
                version: 0,
                compacted: false,
                finished: true,
                release,
                acquire: None,
            };
        }

        if self.branches.len() >= MAX_TRACKED_BRANCHES && !self.branches.contains_key(&key) {
            let _ = self.reap_expired(now_ms);
            if self.branches.len() >= MAX_TRACKED_BRANCHES {
                if let Some(oldest) = self
                    .branches
                    .iter()
                    .min_by_key(|e| e.value().expires_at_ms)
                    .map(|e| e.key().clone())
                {
                    self.branches.remove(&oldest);
                }
            }
        }

        let mut compacted = false;
        let mut release = None;
        let mut next_version = 1u64;

        if let Some(old) = self.branches.get(&key) {
            next_version = old.version;
            let is_prefix_extension = new_hashes.len() >= old.last_hashes.len()
                && new_hashes[..old.last_hashes.len()] == old.last_hashes[..];
            let endpoint_changed = old.holder_endpoint != endpoint;

            if !old.last_hashes.is_empty() && (!is_prefix_extension || endpoint_changed) {
                if !is_prefix_extension {
                    compacted = true;
                    next_version = old.version.saturating_add(1);
                    self.compactions_total.fetch_add(1, Ordering::Relaxed);
                }
                let stale_hashes: Vec<u64> = if endpoint_changed {
                    old.last_hashes.clone()
                } else {
                    let new_set: HashSet<u64> = new_hashes.iter().copied().collect();
                    old.last_hashes
                        .iter()
                        .copied()
                        .filter(|h| !new_set.contains(h))
                        .collect()
                };
                if !stale_hashes.is_empty() {
                    self.releases_total.fetch_add(1, Ordering::Relaxed);
                    release = Some(BranchRetentionDirective {
                        endpoint_base_url: old.holder_endpoint.clone(),
                        branch_key: key.clone(),
                        block_hashes: stale_hashes,
                        ttl_ms: 0,
                    });
                }
            }
        }

        let acquire = if !new_hashes.is_empty() {
            self.acquires_total.fetch_add(1, Ordering::Relaxed);
            self.branches.insert(
                key.clone(),
                BranchEntry {
                    version: next_version,
                    last_hashes: new_hashes.to_vec(),
                    holder_endpoint: endpoint.clone(),
                    expires_at_ms: now_ms.saturating_add(self.ttl_ms),
                },
            );
            Some(BranchRetentionDirective {
                endpoint_base_url: endpoint,
                branch_key: key.clone(),
                block_hashes: new_hashes.to_vec(),
                ttl_ms: self.ttl_ms,
            })
        } else {
            None
        };

        BranchTransition {
            branch_key: key,
            version: next_version,
            compacted,
            finished: false,
            release,
            acquire,
        }
    }
}

/// Format 64-bit external block hashes as canonical 16-char lowercase hex strings
/// accepted by `xengine` `POST /admin/kv/retention`.
pub fn format_external_hashes_hex(hashes: &[u64]) -> Vec<String> {
    hashes.iter().map(|h| format!("{h:016x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normal_extension_preserves_version_and_compaction_releases_stale_diff() {
        let dir = AgentBranchDir::new(60_000);
        let ep = "http://127.0.0.1:8000";

        // Turn 1: initial path [10, 20, 30]
        let t1 = dir.observe_turn(
            Some("t1"),
            "sess-1",
            Some("b0"),
            false,
            ep,
            &[10, 20, 30],
            1_000,
        );
        assert!(!t1.compacted);
        assert_eq!(t1.version, 1);
        assert!(t1.release.is_none());
        assert_eq!(
            t1.acquire.as_ref().expect("acq1").block_hashes,
            vec![10, 20, 30]
        );

        // Turn 2: monotonic multi-turn extension [10, 20, 30, 40] -> NOT a compaction!
        let t2 = dir.observe_turn(
            Some("t1"),
            "sess-1",
            Some("b0"),
            false,
            ep,
            &[10, 20, 30, 40],
            2_000,
        );
        assert!(!t2.compacted);
        assert_eq!(t2.version, 1);
        assert!(t2.release.is_none());

        // Turn 3: context compaction replaces [20, 30, 40] with summary [99] while keeping root [10]!
        let t3 = dir.observe_turn(
            Some("t1"),
            "sess-1",
            Some("b0"),
            false,
            ep,
            &[10, 99],
            3_000,
        );
        assert!(t3.compacted);
        assert_eq!(t3.version, 2);
        assert_eq!(dir.compactions_total(), 1);
        let rel = t3.release.expect("compaction release");
        assert_eq!(rel.block_hashes, vec![20, 30, 40]);
        assert_eq!(t3.acquire.expect("acq3").block_hashes, vec![10, 99]);

        // Turn 4: explicit branch finish releases remaining [10, 99] and removes branch entry.
        let t4 = dir.observe_turn(Some("t1"), "sess-1", Some("b0"), true, ep, &[], 4_000);
        assert!(t4.finished);
        assert_eq!(
            t4.release.expect("finish release").block_hashes,
            vec![10, 99]
        );
        assert!(t4.acquire.is_none());
        assert_eq!(dir.active_branches(), 0);
    }

    #[test]
    fn ttl_expiry_reaps_abandoned_branches() {
        let dir = AgentBranchDir::new(5_000);
        dir.observe_turn(
            None,
            "s1",
            None,
            false,
            "http://127.0.0.1:8001",
            &[1, 2],
            10_000,
        );
        assert_eq!(dir.active_branches(), 1);
        assert!(dir.reap_expired(14_999).is_empty());
        let reaped = dir.reap_expired(15_000);
        assert_eq!(reaped.len(), 1);
        assert_eq!(reaped[0].block_hashes, vec![1, 2]);
        assert_eq!(dir.active_branches(), 0);
    }

    #[tokio::test]
    async fn router_observe_agent_branch_turn_dispatches_xengine_retention_http() {
        use axum::{http::HeaderMap, routing::post, Json, Router as AxumRouter};
        use std::sync::{Arc, Mutex};

        type RecordedRetentionCall = (Option<String>, serde_json::Value);
        let received: Arc<Mutex<Vec<RecordedRetentionCall>>> = Arc::new(Mutex::new(Vec::new()));
        let rec_clone = Arc::clone(&received);
        let app = AxumRouter::new().route(
            "/admin/kv/retention",
            post(move |headers: HeaderMap, Json(payload): Json<serde_json::Value>| {
                let rec = Arc::clone(&rec_clone);
                async move {
                    let auth = headers
                        .get(axum::http::header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string);
                    rec.lock().expect("lock").push((auth, payload));
                    Json(serde_json::json!({"affected_hashes": 1, "active_branches": 1, "tracked_hashes": 1, "pinned_roots": 0}))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let base_url = format!("http://{addr}");

        let router = crate::Router::new();
        let mut h1 = [0u8; 32];
        h1[31] = 0x11;
        let mut h2 = [0u8; 32];
        h2[31] = 0x22;
        let mut h3 = [0u8; 32];
        h3[31] = 0x33;

        // Turn 1: acquire [h1, h2] with forwarded Bearer auth
        let t1 = router.observe_agent_branch_turn(
            Some("t1"),
            "sess-e2e",
            Some("b0"),
            false,
            &base_url,
            &[h1, h2],
            Some("Bearer test-secret"),
        );
        assert!(!t1.compacted);
        for _ in 0..40 {
            if !received.lock().expect("lock").is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        // Turn 2: compaction -> replaces h2 with h3 while keeping root h1!
        let t2 = router.observe_agent_branch_turn(
            Some("t1"),
            "sess-e2e",
            Some("b0"),
            false,
            &base_url,
            &[h1, h3],
            Some("Bearer test-secret"),
        );
        assert!(t2.compacted);

        // Wait briefly for background sequential HTTP dispatches (1 acq + 1 rel + 1 acq = 3).
        for _ in 0..40 {
            if received.lock().expect("lock").len() >= 3 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        let msgs = received.lock().expect("lock").clone();
        assert_eq!(msgs.len(), 3, "expected 3 retention calls, got {msgs:?}");
        // Verify auth forwarding on every call AND strict release-before-acquire ordering on turn 2!
        assert!(msgs
            .iter()
            .all(|(auth, _)| auth.as_deref() == Some("Bearer test-secret")));
        assert_eq!(msgs[0].1["op"], "branch_acquire");
        assert_eq!(msgs[1].1["op"], "branch_release");
        assert_eq!(msgs[1].1["branch_id"], "t1:sess-e2e:b0");
        assert_eq!(
            msgs[1].1["block_hashes"],
            serde_json::json!(["0000000000000022"])
        );
        assert_eq!(msgs[2].1["op"], "branch_acquire");
        assert_eq!(
            msgs[2].1["block_hashes"],
            serde_json::json!(["0000000000000011", "0000000000000033"])
        );
        // Wait for counter update right after response returns.
        for _ in 0..20 {
            if router.agent_retention_sync_stats().0 >= 3 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(router.agent_retention_sync_stats(), (3, 0));
        srv.abort();
    }
}
