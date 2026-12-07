//! End-to-end HTTP integration tests for the native Rust Nebula KV Cache Manager (`crates/kv`),
//! including cross-replica prefix sharing & deduplication for replicated `zstep` deployments.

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
async fn zstep_replicated_prefix_sharing_and_deduplication_e2e() {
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

    // Replica 0 (zstep-qwen-0) writes both prefix chunks.
    client
        .put_chunk(
            "zstep-qwen",
            "zstep-qwen-0",
            &hashes[0],
            payload_0.clone(),
            Some(16),
            Some("tenant-a"),
        )
        .await
        .unwrap();
    client
        .put_chunk(
            "zstep-qwen",
            "zstep-qwen-0",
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

    // Replica 1 (zstep-qwen-1) writes the same prefix chunk -> deduplicated without doubling L1 RAM.
    client
        .put_chunk(
            "zstep-qwen",
            "zstep-qwen-1",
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

    // Cold Replica 2 (zstep-qwen-2) reads the shared prefix chunk via both instance fallback and /shared.
    let fetched_via_fallback = client
        .get_chunk("zstep-qwen", "zstep-qwen-2", &hashes[1])
        .await
        .unwrap()
        .expect("cold replica must hit sibling's shared prefix chunk");
    assert_eq!(fetched_via_fallback, payload_1);

    let fetched_shared = client
        .get_shared_chunk("zstep-qwen", &hashes[0])
        .await
        .unwrap()
        .expect("shared endpoint must return chunk");
    assert_eq!(fetched_shared, payload_0);

    // Lookup reports 32 warm prefix tokens for zstep-qwen.
    let lookup = client.lookup("zstep-qwen", &tokens).await.unwrap();
    assert_eq!(lookup.matched_tokens, 32);
    assert!(lookup.layout_info.contains_key("zstep-qwen-0"));

    // Pin -> Unpin -> Clear lifecycle over HTTP.
    let pin = client
        .pin("zstep-qwen-0", Some(KvTier::L1Dram), &tokens, Some(120))
        .await
        .unwrap();
    assert_eq!(pin.num_tokens, 32);

    let unpin = client.unpin("zstep-qwen-0", &tokens).await.unwrap();
    assert_eq!(unpin.num_tokens, 32);

    let cleared = client
        .clear("zstep-qwen-0", Some(KvTier::L1Dram))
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
