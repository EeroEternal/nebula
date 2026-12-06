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

    // 6. Test `nebula context set/use/list` with isolated context file
    let ctx_path = std::env::temp_dir().join(format!(
        "nebula-ctx-test-{}.json",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let out_ctx = Command::new(nebula_bin())
        .env("NEBULA_CONTEXT_FILE", &ctx_path)
        .args([
            "context",
            "set",
            "dev",
            "--meta-endpoint",
            &meta_uri,
            "--json",
        ])
        .output()
        .unwrap();
    assert!(out_ctx.status.success());

    // Now `nebula capacity --json` picks up meta_endpoint automatically from active context!
    let out_cap = Command::new(nebula_bin())
        .env("NEBULA_CONTEXT_FILE", &ctx_path)
        .env_remove("NEBULA_META_ENDPOINT")
        .env_remove("ETCD_ENDPOINT")
        .args(["capacity", "--json"])
        .output()
        .unwrap();
    assert!(out_cap.status.success());
    let cap_json: serde_json::Value = serde_json::from_slice(&out_cap.stdout).unwrap();
    assert_eq!(cap_json["summary"]["nodes"], 0);

    let _ = std::fs::remove_file(&ctx_path);
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_mcp_server_stdio_jsonrpc_contract() {
    use std::io::Write;
    use std::process::Stdio;

    let store = Arc::new(LocalMetaStore::in_memory());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, meta::server::build_router(store))
            .await
            .unwrap();
    });
    let meta_uri = format!("nebula://{addr}");

    let mut child = Command::new(nebula_bin())
        .args(["--meta-endpoint", &meta_uri, "serve", "mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let payload = concat!(
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n",
        "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\",\"params\":{}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{\"name\":\"nebula_capacity\",\"arguments\":{}}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"tools/call\",\"params\":{\"name\":\"nebula_plan\",\"arguments\":{\"manifest\":\"api_version: nebula/v1\\npools:\\n  - pool_id: p1\\n    display_name: Pool 1\\n\"}}}\n",
    );
    child
        .stdin
        .take()
        .unwrap()
        .write_all(payload.as_bytes())
        .unwrap();

    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "mcp server failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let stdout_str = String::from_utf8(out.stdout).unwrap();
    let lines: Vec<serde_json::Value> = stdout_str
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("invalid json-rpc line"))
        .collect();
    assert_eq!(
        lines.len(),
        4,
        "expected 4 JSON-RPC responses (notification skipped)"
    );
    assert_eq!(lines[0]["id"], 1);
    assert_eq!(lines[0]["result"]["serverInfo"]["name"], "nebula");

    assert_eq!(lines[1]["id"], 2);
    let tools = lines[1]["result"]["tools"].as_array().unwrap();
    assert!(tools.len() >= 14);
    assert!(tools.iter().any(|t| t["name"] == "nebula_observe_doctor"));
    assert!(tools.iter().any(|t| t["name"] == "nebula_plan"));

    assert_eq!(lines[2]["id"], 3);
    assert_eq!(lines[2]["result"]["isError"], false);
    let cap_text = lines[2]["result"]["content"][0]["text"].as_str().unwrap();
    let cap_val: serde_json::Value = serde_json::from_str(cap_text).unwrap();
    assert_eq!(cap_val["total_gpus"], 0);

    assert_eq!(lines[3]["id"], 4);
    assert_eq!(lines[3]["result"]["isError"], false);
    let plan_text = lines[3]["result"]["content"][0]["text"].as_str().unwrap();
    let plan_val: serde_json::Value = serde_json::from_str(plan_text).unwrap();
    assert_eq!(plan_val["create_count"], 1);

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
