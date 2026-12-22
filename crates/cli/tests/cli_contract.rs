use std::net::SocketAddr;
use std::process::Command;
use std::sync::Arc;

use meta::LocalMetaStore;

fn nebula_bin() -> &'static str {
    env!("CARGO_BIN_EXE_nebula")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_agent_contract_exit_codes_json_and_context() {
    // 1. Start an in-process MetaStore HTTP/SSE server on an ephemeral port.
    let store = Arc::new(LocalMetaStore::in_memory());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, meta::server::build_router(store))
            .await
            .unwrap();
    });
    let meta_uri = format!("nebula://{addr}");

    // Verify /metrics Prometheus endpoint on meta server.
    let metrics_text = reqwest::get(format!("http://{addr}/metrics"))
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(metrics_text.contains("nebula_meta_requests_total"));
    assert!(metrics_text.contains("nebula_meta_ephemeral_writes_total"));
    assert!(metrics_text.contains("nebula_meta_watch_streams_active"));

    // 2. Test `nebula version --json`
    let out = Command::new(nebula_bin())
        .args(["version", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["name"], "nebula");
    assert_eq!(v["mode"], "headless-cli");

    // 3. Test `nebula meta put --expected-revision 0 --json` and CAS conflict exit code 4
    let out = Command::new(nebula_bin())
        .args([
            "--meta-endpoint",
            &meta_uri,
            "meta",
            "put",
            "/test/k1",
            "{\"ok\":true}",
            "--expected-revision",
            "0",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());

    let out_cas = Command::new(nebula_bin())
        .args([
            "--meta-endpoint",
            &meta_uri,
            "meta",
            "put",
            "/test/k1",
            "{\"ok\":false}",
            "--expected-revision",
            "0",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(out_cas.status.code(), Some(4));
    let err_json: serde_json::Value = serde_json::from_slice(&out_cas.stderr).unwrap();
    assert_eq!(err_json["ok"], false);
    assert_eq!(err_json["error"]["code"], "CONFLICT");

    // 4. Test Not Found exit code 3 + structured error envelope
    let out_nf = Command::new(nebula_bin())
        .args([
            "--meta-endpoint",
            &meta_uri,
            "meta",
            "get",
            "/test/does-not-exist",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(out_nf.status.code(), Some(3));
    let nf_json: serde_json::Value = serde_json::from_slice(&out_nf.stderr).unwrap();
    assert_eq!(nf_json["error"]["code"], "NOT_FOUND");

    // 5. Test `nebula observe doctor --meta-only --json`
    let out_doc = Command::new(nebula_bin())
        .args([
            "--meta-endpoint",
            &meta_uri,
            "observe",
            "doctor",
            "--meta-only",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(out_doc.status.success());
    let doc_json: serde_json::Value = serde_json::from_slice(&out_doc.stdout).unwrap();
    assert_eq!(doc_json["healthy"], true);

    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_gitops_plan_and_apply_yaml_manifest() {
    let store = Arc::new(LocalMetaStore::in_memory());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, meta::server::build_router(store))
            .await
            .unwrap();
    });
    let meta_uri = format!("nebula://{addr}");

    let manifest_path = std::env::temp_dir().join(format!(
        "nebula-gitops-test-{}.yaml",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let yaml_content = r#"
api_version: nebula/v1
pools:
  - pool_id: pool-h100
    display_name: Production H100 Pool
    role: general
    node_ids: ["node-a"]
slos:
  - model_uid: qwen-72b
    availability_target: 0.995
    ttft_p95_ms: 450.0
"#;
    std::fs::write(&manifest_path, yaml_content).unwrap();

    // 1. Plan before apply: 2 creates
    let out_plan = Command::new(nebula_bin())
        .args([
            "--meta-endpoint",
            &meta_uri,
            "plan",
            "-f",
            manifest_path.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        out_plan.status.success(),
        "plan failed: {}",
        String::from_utf8_lossy(&out_plan.stderr)
    );
    let plan_v: serde_json::Value = serde_json::from_slice(&out_plan.stdout).unwrap();
    assert_eq!(plan_v["create_count"], 2);
    assert_eq!(plan_v["update_count"], 0);

    // 2. Apply --dry-run does not mutate
    let out_dry = Command::new(nebula_bin())
        .args([
            "--meta-endpoint",
            &meta_uri,
            "apply",
            "-f",
            manifest_path.to_str().unwrap(),
            "--dry-run",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(out_dry.status.success());
    let dry_v: serde_json::Value = serde_json::from_slice(&out_dry.stdout).unwrap();
    assert_eq!(dry_v["dry_run"], true);

    // 3. Real apply converges pools & slos into MetaStore
    let out_apply = Command::new(nebula_bin())
        .args([
            "--meta-endpoint",
            &meta_uri,
            "apply",
            "-f",
            manifest_path.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        out_apply.status.success(),
        "apply failed: {}",
        String::from_utf8_lossy(&out_apply.stderr)
    );
    let apply_v: serde_json::Value = serde_json::from_slice(&out_apply.stdout).unwrap();
    assert_eq!(apply_v["applied"], true);
    assert_eq!(apply_v["resources"].as_array().unwrap().len(), 2);

    // 4. Re-plan after apply: 0 creates, 0 updates, 2 unchanged (idempotent!)
    let out_plan2 = Command::new(nebula_bin())
        .args([
            "--meta-endpoint",
            &meta_uri,
            "plan",
            "-f",
            manifest_path.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(out_plan2.status.success());
    let plan_v2: serde_json::Value = serde_json::from_slice(&out_plan2.stdout).unwrap();
    assert_eq!(plan_v2["create_count"], 0);
    assert_eq!(plan_v2["update_count"], 0);
    assert_eq!(plan_v2["unchanged_count"], 2);

    let _ = std::fs::remove_file(&manifest_path);
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_evolith_export_bundle_plan_and_shadow_shapes_contract() {
    let store = Arc::new(LocalMetaStore::in_memory());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, meta::server::build_router(store))
            .await
            .unwrap();
    });
    let meta_uri = format!("nebula://{addr}");

    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();

    // 1. Valid Evolith `export-nebula` bundle (`hy4_flash` + `dfly2` + `CHUNK=4096` + `XENGINE_*` env)
    let bundle_path = std::env::temp_dir().join(format!("evolith-bundle-{ts}.json"));
    let bundle_json = serde_json::json!({
        "profile": "sm120_6000d_hy4_flash_xengine",
        "model_uid": "hy4-flash",
        "model_name": "/models/Hy4-flash",
        "engine_type": "xengine",
        "hardware": "nvidia_sm120",
        "model_family": "hy4_flash",
        "docker_image": "ghcr.io/eeroeternal/xengine:sm120",
        "replicas": 1,
        "extra_args": [
            "--world-size", "8",
            "--page-block-tokens", "128",
            "--max-prefill-chunk", "4096",
            "--enable-prefix-caching",
            "--speculative-method", "dfly2",
            "--num-speculative-tokens", "5"
        ],
        "env": {
            "XENGINE_BACKEND": "cuda",
            "XENGINE_SHM_ENABLE_PXB_BFP": "1",
            "XENGINE_HY4_ENABLE_FUSED_IHC": "1"
        }
    });
    std::fs::write(
        &bundle_path,
        serde_json::to_string_pretty(&bundle_json).unwrap(),
    )
    .unwrap();

    let out_plan = Command::new(nebula_bin())
        .args([
            "--meta-endpoint",
            &meta_uri,
            "plan",
            "-f",
            bundle_path.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        out_plan.status.success(),
        "evolith bundle plan failed: {}",
        String::from_utf8_lossy(&out_plan.stderr)
    );
    let plan_v: serde_json::Value = serde_json::from_slice(&out_plan.stdout).unwrap();
    assert_eq!(plan_v["create_count"], 1);
    assert_eq!(plan_v["capacity"]["requested_gpu_delta"], 8);

    // 2. Evolith bundle with forbidden env key (`LD_PRELOAD`) must fail closed.
    let bad_bundle_path = std::env::temp_dir().join(format!("evolith-bad-bundle-{ts}.json"));
    let bad_json = serde_json::json!({
        "model_uid": "bad-model",
        "model_name": "/models/bad",
        "engine_type": "xengine",
        "replicas": 1,
        "env": {
            "LD_PRELOAD": "/tmp/evil.so"
        }
    });
    std::fs::write(&bad_bundle_path, bad_json.to_string()).unwrap();
    let out_bad = Command::new(nebula_bin())
        .args([
            "--meta-endpoint",
            &meta_uri,
            "plan",
            "-f",
            bad_bundle_path.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(!out_bad.status.success());
    assert!(String::from_utf8_lossy(&out_bad.stderr).contains("not allowlisted"));

    let _ = std::fs::remove_file(&bundle_path);
    let _ = std::fs::remove_file(&bad_bundle_path);
    server.abort();
}
