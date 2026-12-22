use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use meta::{LocalMetaConfig, LocalMetaStore, MetaStore, MetaStoreHandle};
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
