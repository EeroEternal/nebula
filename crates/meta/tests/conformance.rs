use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use meta::{
    CacheConfig, CachedMetaStore, LocalMetaConfig, LocalMetaStore, MetaStore, MetaStoreHandle,
    PrefixRouterMetaStore,
};
use tokio_stream::StreamExt;

/// Shared behavioral contract verified against every MetaStore implementation.
async fn run_core_conformance(store: &dyn MetaStore) {
    // 1. Put / Get / Delete / Prefix snapshot
    assert!(store.get("/models/m1/spec").await.unwrap().is_none());
    let r1 = store
        .put("/models/m1/spec", b"spec-v1".to_vec(), None)
        .await
        .unwrap();
    let r2 = store
        .put("/models/m2/spec", b"spec-v2".to_vec(), None)
        .await
        .unwrap();
    let _r3 = store
        .put("/models_extra/x", b"unrelated".to_vec(), None)
        .await
        .unwrap();
    assert!(r2 > r1);

    let (v, rev) = store.get("/models/m1/spec").await.unwrap().unwrap();
    assert_eq!(v, b"spec-v1");
    assert_eq!(rev, r1);

    let (items, snap_rev) = store.list_prefix_snapshot("/models/").await.unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].0, "/models/m1/spec");
    assert_eq!(items[1].0, "/models/m2/spec");
    assert!(snap_rev >= r2);

    // 2. Watch replay from snap_rev + live updates
    let r_between = store
        .put("/models/m3/spec", b"spec-v3".to_vec(), None)
        .await
        .unwrap();
    let mut stream = store
        .watch_prefix("/models/", Some(snap_rev))
        .await
        .unwrap();

    // Missed write between snapshot and watch must be replayed seamlessly.
    let ev_replay = tokio::time::timeout(Duration::from_secs(2), stream.next())
        .await
        .expect("replay watch timed out")
        .expect("watch stream closed unexpectedly");
    assert_eq!(ev_replay.key, "/models/m3/spec");
    assert_eq!(ev_replay.value.as_deref(), Some(b"spec-v3".as_slice()));
    assert_eq!(ev_replay.revision, r_between);

    // Live delete event.
    let r_del = store.delete("/models/m1/spec").await.unwrap();
    let ev_del = tokio::time::timeout(Duration::from_secs(2), stream.next())
        .await
        .expect("live delete watch timed out")
        .expect("watch stream closed unexpectedly");
    assert_eq!(ev_del.key, "/models/m1/spec");
    assert!(ev_del.value.is_none());
    assert_eq!(ev_del.revision, r_del);

    // 3. Guarded CAS
    let (ok, p1_rev) = store
        .compare_and_swap("/placements/m2", 0, b"plan-1".to_vec())
        .await
        .unwrap();
    assert!(ok);
    let (ok_stale, cur) = store
        .compare_and_swap("/placements/m2", 0, b"plan-stale".to_vec())
        .await
        .unwrap();
    assert!(!ok_stale);
    assert_eq!(cur, p1_rev);

    let (ok_bad_guard, _) = store
        .compare_and_swap_guarded(
            "/placements/m2",
            p1_rev,
            b"plan-2".to_vec(),
            &[("/models/m2/spec".to_string(), r2 + 999)],
        )
        .await
        .unwrap();
    assert!(!ok_bad_guard);

    let (ok_good_guard, p2_rev) = store
        .compare_and_swap_guarded(
            "/placements/m2",
            p1_rev,
            b"plan-2".to_vec(),
            &[("/models/m2/spec".to_string(), r2)],
        )
        .await
        .unwrap();
    assert!(ok_good_guard);
    assert!(p2_rev > p1_rev);

    // 4. Shared Lease lifecycle
    let lease_id = store.grant_lease(30).await.unwrap();
    store
        .put_with_lease("/nodes/n1/status", b"ready".to_vec(), lease_id)
        .await
        .unwrap();
    store
        .put_with_lease("/endpoints/m2/0", b"10.0.0.1:8000".to_vec(), lease_id)
        .await
        .unwrap();
    store.keep_alive_lease(lease_id).await.unwrap();
    assert!(store.get("/nodes/n1/status").await.unwrap().is_some());
    assert!(store.get("/endpoints/m2/0").await.unwrap().is_some());

    store.revoke_lease(lease_id).await.unwrap();
    assert!(store.get("/nodes/n1/status").await.unwrap().is_none());
    assert!(store.get("/endpoints/m2/0").await.unwrap().is_none());
}

#[tokio::test]
async fn local_in_memory_conformance() {
    let store = LocalMetaStore::in_memory();
    run_core_conformance(&store).await;
}

#[tokio::test]
async fn wal_persistence_snapshot_and_ephemeral_separation() {
    let dir = std::env::temp_dir().join(format!(
        "nebula-meta-wal-test-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let cfg = || LocalMetaConfig {
        ephemeral_prefixes: vec!["/stats/".to_string()],
        sweep_interval_ms: 0,
        ..LocalMetaConfig::default()
    };

    {
        let store = LocalMetaStore::open_wal(&dir, cfg()).unwrap();
        store
            .put("/deployments/qwen", b"replicas=4".to_vec(), None)
            .await
            .unwrap();
        store
            .put("/stats/node-1", b"gpu=90%".to_vec(), None)
            .await
            .unwrap();
        assert!(store.get("/stats/node-1").await.unwrap().is_some());
    }

    // Reopen from WAL: durable key survives, ephemeral key skipped WAL.
    {
        let store = LocalMetaStore::open_wal(&dir, cfg()).unwrap();
        let (v, _) = store.get("/deployments/qwen").await.unwrap().unwrap();
        assert_eq!(v, b"replicas=4");
        assert!(store.get("/stats/node-1").await.unwrap().is_none());

        store
            .put("/placements/qwen", b"node-1".to_vec(), None)
            .await
            .unwrap();
        store.compact_snapshot().await.unwrap();
    }

    // Reopen after snapshot compaction.
    {
        let store = LocalMetaStore::open_wal(&dir, cfg()).unwrap();
        assert_eq!(
            store.get("/deployments/qwen").await.unwrap().unwrap().0,
            b"replicas=4"
        );
        assert_eq!(
            store.get("/placements/qwen").await.unwrap().unwrap().0,
            b"node-1"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn remote_http_sse_server_and_handle_conformance() {
    let backend = Arc::new(LocalMetaStore::in_memory());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        axum::serve(listener, meta::server::build_router(backend))
            .await
            .unwrap();
    });

    let uri = format!("nebula://{addr}");
    let handle = MetaStoreHandle::connect(&[uri]).await.unwrap();
    run_core_conformance(&handle).await;

    server_task.abort();
}

#[tokio::test]
async fn prefix_router_hot_cold_composition() {
    let cold = Arc::new(LocalMetaStore::in_memory());
    let hot = Arc::new(LocalMetaStore::in_memory());
    let router = PrefixRouterMetaStore::new(cold.clone()).with_route("/stats/", hot.clone());

    router
        .put("/deployments/m1", b"cold-data".to_vec(), None)
        .await
        .unwrap();
    router
        .put("/stats/m1/0", b"hot-data".to_vec(), None)
        .await
        .unwrap();

    // Verify isolation between shards.
    assert!(cold.get("/deployments/m1").await.unwrap().is_some());
    assert!(cold.get("/stats/m1/0").await.unwrap().is_none());
    assert!(hot.get("/stats/m1/0").await.unwrap().is_some());
    assert!(hot.get("/deployments/m1").await.unwrap().is_none());

    // Cross-shard guarded CAS must be rejected explicitly rather than faking atomicity.
    let err = router
        .compare_and_swap_guarded(
            "/deployments/m1",
            1,
            b"next".to_vec(),
            &[("/stats/m1/0".to_string(), 1)],
        )
        .await;
    assert!(err.is_err());
}

#[tokio::test]
async fn deterministic_ttl_and_lease_expiry() {
    let store = LocalMetaStore::with_storage(
        Arc::new(meta::NullStorage),
        LocalMetaConfig {
            sweep_interval_ms: 0,
            ..LocalMetaConfig::default()
        },
    )
    .unwrap();

    let lease_id = store.grant_lease(1).await.unwrap();
    store
        .put_with_lease("/nodes/n-exp/status", b"ok".to_vec(), lease_id)
        .await
        .unwrap();
    store
        .put("/operations/op-1", b"running".to_vec(), Some(100))
        .await
        .unwrap();

    let mut stream = store.watch_prefix("/nodes/", None).await.unwrap();
    // Advance clock far into the future deterministically.
    store.expire_at(u64::MAX / 2).await.unwrap();

    assert!(store.get("/nodes/n-exp/status").await.unwrap().is_none());
    assert!(store.get("/operations/op-1").await.unwrap().is_none());

    let ev = tokio::time::timeout(Duration::from_secs(2), stream.next())
        .await
        .expect("expiry delete event timed out")
        .expect("watch stream closed");
    assert_eq!(ev.key, "/nodes/n-exp/status");
    assert!(ev.value.is_none());
}

#[tokio::test]
async fn cached_meta_store_fanout_and_write_through() {
    let upstream = Arc::new(LocalMetaStore::in_memory());
    upstream
        .put("/endpoints/m1/0", b"10.0.0.1:8000".to_vec(), None)
        .await
        .unwrap();

    let cache = CachedMetaStore::start(
        upstream.clone(),
        CacheConfig {
            cached_prefixes: vec!["/endpoints/".to_string()],
            ..CacheConfig::default()
        },
    );
    assert!(cache.wait_initial_sync(Duration::from_secs(2)).await);

    // Served from local mirror.
    let (v, rev0) = cache.get("/endpoints/m1/0").await.unwrap().unwrap();
    assert_eq!(v, b"10.0.0.1:8000");

    // Two downstream watchers share a single upstream watch stream.
    let mut w1 = cache.watch_prefix("/endpoints/", Some(rev0)).await.unwrap();
    let mut w2 = cache.watch_prefix("/endpoints/", Some(rev0)).await.unwrap();

    // Write-through goes to upstream and fans out to both watchers.
    let rev1 = cache
        .put("/endpoints/m1/1", b"10.0.0.2:8000".to_vec(), None)
        .await
        .unwrap();
    assert!(upstream.get("/endpoints/m1/1").await.unwrap().is_some());

    let ev1 = tokio::time::timeout(Duration::from_secs(2), w1.next())
        .await
        .unwrap()
        .unwrap();
    let ev2 = tokio::time::timeout(Duration::from_secs(2), w2.next())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ev1.key, "/endpoints/m1/1");
    assert_eq!(ev1.revision, rev1);
    assert_eq!(ev2.key, "/endpoints/m1/1");
    assert_eq!(ev2.revision, rev1);

    // Uncached prefix passes straight through to upstream.
    cache
        .put("/deployments/m1", b"spec".to_vec(), None)
        .await
        .unwrap();
    assert_eq!(
        cache.get("/deployments/m1").await.unwrap().unwrap().0,
        b"spec"
    );
}

#[cfg(feature = "raft")]
#[tokio::test]
async fn three_node_raft_cluster_forwarding_and_leader_failover() {
    use meta::{RaftMetaConfig, RaftMetaStore};
    use std::collections::BTreeMap;

    // Bind 3 ephemeral ports first.
    let l1 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let l2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let l3 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a1 = l1.local_addr().unwrap();
    let a2 = l2.local_addr().unwrap();
    let a3 = l3.local_addr().unwrap();

    let mut peers = BTreeMap::new();
    peers.insert(1, format!("http://{a1}"));
    peers.insert(2, format!("http://{a2}"));
    peers.insert(3, format!("http://{a3}"));

    let mut c1 = RaftMetaConfig::new(1, peers.clone(), None);
    let mut c2 = RaftMetaConfig::new(2, peers.clone(), None);
    let mut c3 = RaftMetaConfig::new(3, peers.clone(), None);
    for c in [&mut c1, &mut c2, &mut c3] {
        c.heartbeat_interval_ms = 100;
        c.election_timeout_min_ms = 300;
        c.election_timeout_max_ms = 600;
    }

    let n1 = RaftMetaStore::start(c1).await.unwrap();
    let n2 = RaftMetaStore::start(c2).await.unwrap();
    let n3 = RaftMetaStore::start(c3).await.unwrap();

    let t1 = tokio::spawn({
        let app = n1.build_combined_router();
        async move { axum::serve(l1, app).await.unwrap() }
    });
    let t2 = tokio::spawn({
        let app = n2.build_combined_router();
        async move { axum::serve(l2, app).await.unwrap() }
    });
    let t3 = tokio::spawn({
        let app = n3.build_combined_router();
        async move { axum::serve(l3, app).await.unwrap() }
    });

    n1.initialize_cluster().await.unwrap();

    // Wait for initial leader election.
    let mut leader_id = None;
    for _ in 0..50 {
        if let Some(lid) = n1.current_leader().await {
            leader_id = Some(lid);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let initial_leader = leader_id.expect("3-node raft cluster failed to elect a leader");

    // Pick a follower and write through it (verifying transparent follower -> leader forwarding).
    let follower = match initial_leader {
        1 => &n2,
        2 => &n3,
        _ => &n1,
    };
    let rev1 = follower
        .put("/deployments/llama", b"replicas=16".to_vec(), None)
        .await
        .unwrap();
    assert!(rev1 >= 1);

    // Wait briefly for replication to all 3 nodes.
    tokio::time::sleep(Duration::from_millis(300)).await;
    for node in [&n1, &n2, &n3] {
        let got = node.get("/deployments/llama").await.unwrap();
        assert_eq!(got.map(|(v, _)| v), Some(b"replicas=16".to_vec()));
    }

    // Kill the initial leader and verify automatic failover + continued writes via MetaStoreHandle.
    match initial_leader {
        1 => {
            let _ = n1.raft_handle().shutdown().await;
            t1.abort();
        }
        2 => {
            let _ = n2.raft_handle().shutdown().await;
            t2.abort();
        }
        _ => {
            let _ = n3.raft_handle().shutdown().await;
            t3.abort();
        }
    }

    let survivor = match initial_leader {
        1 => &n2,
        2 => &n3,
        _ => &n1,
    };
    let mut new_leader = None;
    for _ in 0..60 {
        if let Some(lid) = survivor.current_leader().await {
            if lid != initial_leader {
                new_leader = Some(lid);
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        new_leader.is_some(),
        "surviving 2 nodes failed to elect a new leader after killing node {initial_leader}"
    );

    // Multi-endpoint client automatically fails over across endpoints and writes succeed.
    let client = MetaStoreHandle::connect(&[
        format!("nebula://{a1}"),
        format!("nebula://{a2}"),
        format!("nebula://{a3}"),
    ])
    .await
    .unwrap();

    // Previous committed key is intact.
    assert_eq!(
        client.get("/deployments/llama").await.unwrap().unwrap().0,
        b"replicas=16"
    );
    // New write commits on the new majority.
    let rev2 = client
        .put("/placements/llama", b"pool-a".to_vec(), None)
        .await
        .unwrap();
    assert!(rev2 > rev1);
    assert_eq!(
        client.get("/placements/llama").await.unwrap().unwrap().0,
        b"pool-a"
    );

    t1.abort();
    t2.abort();
    t3.abort();
}

#[cfg(feature = "raft")]
#[tokio::test]
async fn raft_ephemeral_prefix_bypasses_consensus_log() {
    use meta::{RaftMetaConfig, RaftMetaStore};
    use std::collections::BTreeMap;

    let l1 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a1 = l1.local_addr().unwrap();
    let mut peers = BTreeMap::new();
    peers.insert(1, format!("http://{a1}"));

    let store = RaftMetaStore::start(RaftMetaConfig::new(1, peers, None))
        .await
        .unwrap();
    let app = store.build_combined_router();
    let t1 = tokio::spawn(async move {
        let _ = axum::serve(l1, app).await;
    });
    store.initialize_cluster().await.unwrap();

    for _ in 0..50 {
        if store.current_leader().await == Some(1) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(store.current_leader().await, Some(1));

    // Durable control-plane write advances Raft log.
    store
        .put("/deployments/qwen", b"replicas=2".to_vec(), None)
        .await
        .unwrap();
    let log_idx_before = store.raft_handle().metrics().borrow().last_log_index;
    assert!(log_idx_before.is_some());

    // Subscribe to watch stream on telemetry prefix.
    let mut stream = store.watch_prefix("/stats/", None).await.unwrap();

    // High-frequency telemetry writes must bypass Raft consensus & WAL.
    for i in 0..25u32 {
        let payload = format!("pending={i}").into_bytes();
        store
            .put("/stats/qwen/0", payload, Some(60_000))
            .await
            .unwrap();
    }
    store
        .put("/download_progress/qwen", b"80%".to_vec(), Some(60_000))
        .await
        .unwrap();

    let log_idx_after = store.raft_handle().metrics().borrow().last_log_index;
    assert_eq!(
        log_idx_before, log_idx_after,
        "ephemeral telemetry writes must not advance Raft log index"
    );
    assert_eq!(store.ephemeral_writes_total(), 26);

    // Reads & prefix listing transparently see ephemeral entries.
    assert_eq!(
        store.get("/stats/qwen/0").await.unwrap().unwrap().0,
        b"pending=24"
    );
    let listed = store.list_prefix("/stats/").await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].0, "/stats/qwen/0");

    // Watch stream receives live ephemeral events.
    let ev = tokio::time::timeout(Duration::from_secs(2), stream.next())
        .await
        .expect("watch timed out")
        .expect("watch closed");
    assert_eq!(ev.key, "/stats/qwen/0");

    // Ephemeral delete also bypasses Raft log.
    store.delete("/stats/qwen/0").await.unwrap();
    assert!(store.get("/stats/qwen/0").await.unwrap().is_none());
    assert_eq!(
        log_idx_before,
        store.raft_handle().metrics().borrow().last_log_index
    );
    assert_eq!(store.ephemeral_writes_total(), 27);

    t1.abort();
}
