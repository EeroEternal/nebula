//! End-to-end HTTP integration tests for the native Rust Nebula KV Cache Manager (`crates/kv`),
//! including cross-replica prefix sharing & deduplication for replicated `xengine` deployments.

use std::sync::Arc;

use bytes::Bytes;
use kv::{
    build_router, token_chunk_hashes, KvStoreConfig, KvTier, NebulaKvClient, NebulaKvManager,
};

async fn spawn_test_server(config: KvStoreConfig) -> String {
    let mgr = Arc::new(NebulaKvManager::new(config).unwrap());
    let app = build_router(mgr);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

#[tokio::test]
async fn xengine_replicated_prefix_sharing_and_deduplication_e2e() {
    let base = spawn_test_server(KvStoreConfig {
        l1_max_bytes: 1024 * 1024,
        chunk_tokens: 16,
        ..Default::default()
    })
    .await;

    let client = NebulaKvClient::new(&base).unwrap();
    client.health().await.unwrap();

    // Shared system prompt prefix (32 tokens = 2 chunks of 16 tokens).
    let tokens: Vec<u32> = (100..132).collect();
    let hashes = token_chunk_hashes(&tokens, 16);
    assert_eq!(hashes.len(), 2);

    let payload_0 = Bytes::from(vec![0xABu8; 4096]);
    let payload_1 = Bytes::from(vec![0xCDu8; 4096]);

    // Replica 0 (xengine-qwen-0) writes both prefix chunks.
    client
        .put_chunk(
            "xengine-qwen",
            "xengine-qwen-0",
            &hashes[0],
            payload_0.clone(),
            Some(16),
            Some("tenant-a"),
        )
        .await
        .unwrap();
    client
        .put_chunk(
            "xengine-qwen",
            "xengine-qwen-0",
            &hashes[1],
            payload_1.clone(),
            Some(16),
            Some("tenant-a"),
        )
        .await
        .unwrap();

    let stats_after_r0 = client.stats().await.unwrap();
    assert_eq!(stats_after_r0.l1_bytes, 8192);
    assert_eq!(stats_after_r0.dedup_hit_total, 0);

    // Replica 1 (xengine-qwen-1) writes the same prefix chunk -> deduplicated without doubling L1 RAM.
    client
        .put_chunk(
            "xengine-qwen",
            "xengine-qwen-1",
            &hashes[0],
            payload_0.clone(),
            Some(16),
            Some("tenant-a"),
        )
        .await
        .unwrap();
    let stats_after_dedup = client.stats().await.unwrap();
    assert_eq!(stats_after_dedup.dedup_hit_total, 1);
    assert_eq!(
        stats_after_dedup.l1_bytes, 8192,
        "deduplicated chunk must not double-count L1 memory"
    );

    // Cold Replica 2 (xengine-qwen-2) reads the shared prefix chunk via both instance fallback and /shared.
    let fetched_via_fallback = client
        .get_chunk("xengine-qwen", "xengine-qwen-2", &hashes[1])
        .await
        .unwrap()
        .expect("cold replica must hit sibling's shared prefix chunk");
    assert_eq!(fetched_via_fallback, payload_1);

    let fetched_shared = client
        .get_shared_chunk("xengine-qwen", &hashes[0])
        .await
        .unwrap()
        .expect("shared endpoint must return chunk");
    assert_eq!(fetched_shared, payload_0);

    // Lookup reports 32 warm prefix tokens for xengine-qwen.
    let lookup = client.lookup("xengine-qwen", &tokens).await.unwrap();
    assert_eq!(lookup.matched_tokens, 32);
    assert!(lookup.layout_info.contains_key("xengine-qwen-0"));

    // Pin -> Unpin -> Clear lifecycle over HTTP.
    let pin = client
        .pin("xengine-qwen-0", Some(KvTier::L1Dram), &tokens, Some(120))
        .await
        .unwrap();
    assert_eq!(pin.num_tokens, 32);

    let unpin = client.unpin("xengine-qwen-0", &tokens).await.unwrap();
    assert_eq!(unpin.num_tokens, 32);

    let cleared = client
        .clear("xengine-qwen-0", Some(KvTier::L1Dram))
        .await
        .unwrap();
    assert_eq!(cleared.num_tokens, 32);

    // Prometheus metrics endpoint exposes dedup and shared_get counters.
    let metrics_text = reqwest::get(format!("{base}/metrics"))
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(metrics_text.contains("nebula_kv_dedup_hit_total 1"));
    assert!(metrics_text.contains("nebula_kv_shared_get_hit_total 2"));
}

#[tokio::test]
async fn l2_persisted_chunks_survive_kv_server_restart_over_http() {
    let dir = std::env::temp_dir().join(format!(
        "nebula-kv-e2e-restart-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);

    let cfg = KvStoreConfig {
        l1_max_bytes: 0, // persist directly to L2 NVMe/disk
        l2_disk_dir: Some(dir.clone()),
        l2_max_bytes: 1024 * 1024,
        chunk_tokens: 16,
        ..Default::default()
    };

    let tokens: Vec<u32> = (500..516).collect();
    let hashes = token_chunk_hashes(&tokens, 16);
    let payload = Bytes::from(vec![0x7Eu8; 2048]);

    // First server instance writes chunk & pins it.
    {
        let base1 = spawn_test_server(cfg.clone()).await;
        let client1 = NebulaKvClient::new(&base1).unwrap();
        client1
            .put_chunk(
                "xengine-qwen",
                "xengine-qwen-0",
                &hashes[0],
                payload.clone(),
                Some(16),
                None,
            )
            .await
            .unwrap();
        let pin = client1
            .pin("xengine-qwen-0", Some(KvTier::L2Disk), &tokens, Some(180))
            .await
            .unwrap();
        assert_eq!(pin.num_tokens, 16);
    }

    // Second server instance boots against the same L2 directory -> recovers chunk & pin!
    let base2 = spawn_test_server(cfg).await;
    let client2 = NebulaKvClient::new(&base2).unwrap();
    let stats = client2.stats().await.unwrap();
    assert_eq!(stats.l2_recovered_chunks, 1);
    assert_eq!(stats.l2_chunks, 1);
    assert_eq!(stats.l2_bytes, 2048);
    assert_eq!(stats.pinned_chunks, 1);

    let lookup = client2.lookup("xengine-qwen", &tokens).await.unwrap();
    assert_eq!(lookup.matched_tokens, 16);
    assert_eq!(
        lookup.layout_info.get("xengine-qwen-0"),
        Some(&("L2Disk".to_string(), 16))
    );

    let fetched = client2
        .get_shared_chunk("xengine-qwen", &hashes[0])
        .await
        .unwrap()
        .expect("recovered L2 chunk must be readable after restart");
    assert_eq!(fetched, payload);

    let _ = std::fs::remove_dir_all(&dir);
}
