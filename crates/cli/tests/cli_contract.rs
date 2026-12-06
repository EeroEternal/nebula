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
