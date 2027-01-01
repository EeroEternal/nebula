use std::sync::Arc;
use std::time::Duration;

use common::endpoint::ATTACHED_XENGINE_NODE;
use common::{EndpointInfo, EndpointKind, EndpointStatus, ReplicaRole};
use meta::MetaStore;

use crate::error::{CliError, CliResult};
use control::now_ms;

const TTL_MS: u64 = 15_000;

pub async fn run_local(
    model: &str,
    args: &[String],
    startup_limit: Option<std::num::NonZeroU32>,
    stack: impl std::future::Future<Output = CliResult>,
) -> CliResult {
    run_local_on_port(8000, model, args, startup_limit, false, stack).await
}

pub async fn run_local_on_port(
    engine_port: u16,
    model: &str,
    args: &[String],
    startup_limit: Option<std::num::NonZeroU32>,
    allow_slash_model_name: bool,
    stack: impl std::future::Future<Output = CliResult>,
) -> CliResult {
    derive_model_uid_inner(model, allow_slash_model_name)?;
    let port_str = engine_port.to_string();
    let mut engine = tokio::process::Command::new("xe-server");
    engine
        .args([
            "serve",
            "--host",
            "127.0.0.1",
            "--port",
            &port_str,
            "--served-model-name",
            model,
        ])
        .args(args)
        .kill_on_drop(true);
    for (name, _) in std::env::vars_os() {
        if name.as_encoded_bytes().starts_with(b"NEBULA_") {
            engine.env_remove(name);
        }
    }
    let engine_origin = format!("http://127.0.0.1:{engine_port}");
    let qualification = startup_limit
        .map(|limit| {
            Attachment::new_with_options(&engine_origin, model.to_owned(), allow_slash_model_name)
                .map(|probe| (limit, probe))
        })
        .transpose()?;
    let mut child = engine.spawn()?;
    if let Some((limit, probe)) = qualification {
        for attempt in 1..=2 {
            let samples = tokio::select! {
                status = child.wait() => return Err(CliError::general(format!("XEngine exited during qualification: {}", status?))),
                signal = tokio::signal::ctrl_c() => {
                    stop_engine(&mut child).await?;
                    signal?;
                    return Ok(());
                }
                result = probe.startup_samples() => match result {
                    Ok(samples) => samples,
                    Err(error) => {
                        stop_engine(&mut child).await?;
                        return Err(error);
                    }
                },
            };
            let median = startup_median(samples);
            eprintln!("XEngine startup attempt={attempt} samples_us_per_token={samples:?} median={median} limit={limit}");
            if median <= u128::from(limit.get()) {
                break;
            }
            stop_engine(&mut child).await?;
            if attempt == 2 {
                return Err(CliError::general(
                    "XEngine missed startup latency limit twice",
                ));
            }
            eprintln!("Restarting slow local XEngine before gateway startup");
            child = engine.spawn()?;
        }
    }
    tokio::select! {
        status = child.wait() => Err(CliError::general(format!("local XEngine exited with {}", status?))),
        result = stack => {
            stop_engine(&mut child).await?;
            result
        }
    }
}

fn startup_median(mut samples: [u128; 3]) -> u128 {
    samples.sort_unstable();
    samples[1]
}

async fn stop_engine(child: &mut tokio::process::Child) -> CliResult {
    if child.try_wait()?.is_some() {
        return Ok(());
    }
    let pid = child
        .id()
        .ok_or_else(|| CliError::general("local engine already exited"))?;
    // SIGTERM allows XEngine to drain its worker group before reacquiring PPU memory.
    let sent = tokio::process::Command::new("/usr/bin/kill")
        .args(["-TERM", &pid.to_string()])
        .status()
        .await
        .is_ok_and(|status| status.success());
    if sent {
        if let Ok(status) = tokio::time::timeout(Duration::from_secs(45), child.wait()).await {
            status?;
            return Ok(());
        }
    }
    child.kill().await?;
    Err(CliError::general(
        "forced local engine termination after graceful stop failed",
    ))
}

pub struct Attachment {
    base: String,
    model_uid: String,
    model_name: String,
    client: reqwest::Client,
}

fn derive_model_uid_inner(model: &str, allow_slash: bool) -> CliResult<String> {
    let slash_ok = !allow_slash
        || (!model.starts_with('/')
            && !model.ends_with('/')
            && !model.contains("//")
            && !model.contains(".."));
    let valid_served_name = !model.is_empty()
        && model.len() <= 128
        && model.as_bytes()[0].is_ascii_alphanumeric()
        && slash_ok
        && model.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(b, b'-' | b'_' | b'.')
                || (allow_slash && b == b'/')
        });
    if !valid_served_name {
        return Err(CliError::general(
            "expected a non-trial served model name of 1-128 ASCII letters, digits, '.', '_' or '-', starting with a letter or digit",
        ));
    }

    let model_uid = if control::is_valid_model_uid(model) {
        model.to_string()
    } else {
        let mut uid = String::with_capacity(model.len().min(63));
        let mut prev_hyphen = false;
        for ch in model.chars() {
            let mapped = if ch.is_ascii_alphanumeric() {
                prev_hyphen = false;
                ch.to_ascii_lowercase()
            } else {
                if prev_hyphen {
                    continue;
                }
                prev_hyphen = true;
                '-'
            };
            uid.push(mapped);
        }
        let uid = uid.trim_end_matches('-').to_string();
        if !control::is_valid_model_uid(&uid) {
            return Err(CliError::general(
                "served model name cannot be normalized to a valid model UID (max 63 chars, [a-z0-9][a-z0-9-]*)",
            ));
        }
        uid
    };

    Ok(model_uid)
}

impl Attachment {
    pub fn new(url: &str, model: String) -> CliResult<Self> {
        Self::new_with_options(url, model, false)
    }

    pub fn new_with_options(
        url: &str,
        model: String,
        allow_slash_model_name: bool,
    ) -> CliResult<Self> {
        let url =
            reqwest::Url::parse(url).map_err(|_| CliError::general("invalid --xengine-url"))?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.path() != "/"
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(CliError::general(
                "expected XEngine HTTP origin without credentials or path",
            ));
        }
        let model_uid = derive_model_uid_inner(&model, allow_slash_model_name)?;
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(2))
            .no_proxy()
            .build()?;
        Ok(Self {
            base: url.origin().ascii_serialization(),
            model_uid,
            model_name: model,
            client,
        })
    }

    async fn startup_samples(&self) -> CliResult<[u128; 3]> {
        tokio::time::timeout(Duration::from_secs(1800), async {
            while self.probe().await.is_err() {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        })
        .await
        .map_err(|_| CliError::general("startup qualification readiness timed out"))?;
        const TOKENS: u64 = 384;
        let body = serde_json::json!({
            "model": self.model_name,
            "messages": [{"role":"user","content":"Explain how a database recovers from a power failure. Include a detailed example of transaction logging and recovery."}],
            "temperature":0, "max_tokens":TOKENS, "ignore_eos":true,
            "chat_template_kwargs":{"enable_thinking":false}
        });
        let mut samples = [0; 3];
        for sample in &mut samples {
            let start = std::time::Instant::now();
            let response: serde_json::Value = self
                .client
                .post(format!("{}/v1/chat/completions", self.base))
                .timeout(Duration::from_secs(15))
                .json(&body)
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            if response["usage"]["completion_tokens"].as_u64() != Some(TOKENS) {
                return Err(CliError::general("incomplete startup sample"));
            }
            *sample = start.elapsed().as_micros().div_ceil(u128::from(TOKENS));
        }
        Ok(samples)
    }

    async fn probe_get(&self, path: &str) -> reqwest::Result<(reqwest::StatusCode, Vec<u8>)> {
        let url = format!("{}{path}", self.base);
        let fetch = || async {
            let response = self.client.get(&url).send().await?;
            let status = response.status();
            let bytes = if status == 200 && path == "/v1/models" {
                response.bytes().await?.to_vec()
            } else {
                Vec::new()
            };
            Ok::<_, reqwest::Error>((status, bytes))
        };
        match fetch().await {
            Err(error)
                if error.is_timeout()
                    || error.is_connect()
                    || error.is_request()
                    || error.is_body()
                    || error.is_decode() =>
            {
                tracing::warn!(
                    path,
                    timeout = error.is_timeout(),
                    "retrying XEngine transport failure"
                );
                tokio::time::sleep(Duration::from_millis(100)).await;
                fetch().await
            }
            result => result,
        }
    }

    async fn probe(&self) -> anyhow::Result<()> {
        let (ready, _) = self.probe_get("/ready").await?;
        anyhow::ensure!(ready == 200, "XEngine is not ready");
        let (status, body) = self.probe_get("/v1/models").await?;
        anyhow::ensure!(status == 200, "XEngine catalog unavailable");
        let catalog: serde_json::Value = serde_json::from_slice(&body)?;
        anyhow::ensure!(
            catalog["data"].as_array().is_some_and(|models| models
                .iter()
                .any(|m| m["id"] == self.model_name && m["owned_by"] == "xengine")),
            "XEngine model identity mismatch"
        );
        Ok(())
    }

    pub(crate) async fn refresh(&self, store: &dyn MetaStore) -> CliResult<bool> {
        let key = format!("/endpoints/{}/0", self.model_uid);
        let stats_key = format!("/stats/{}/0", self.model_uid);
        let previous = store.get(&key).await?;
        if let Some((value, _)) = &previous {
            let ep: EndpointInfo = serde_json::from_slice(value)?;
            if ep.node_id != ATTACHED_XENGINE_NODE {
                return Err(CliError::general(
                    "XEngine model already managed by another node",
                ));
            }
        }
        if let Err(error) = self.probe().await {
            if previous.is_some() {
                store.delete(&key).await?;
                store.delete(&stats_key).await?;
                tracing::warn!(%error, "withdrew XEngine endpoint");
            } else {
                tracing::debug!(%error, "waiting for XEngine");
            }
            return Ok(false);
        }
        let info = EndpointInfo {
            node_id: ATTACHED_XENGINE_NODE.into(),
            model_uid: self.model_uid.clone(),
            replica_id: 0,
            plan_version: 0,
            endpoint_kind: EndpointKind::NativeHttp,
            api_flavor: "openai".into(),
            engine_type: Some("xengine".into()),
            role: ReplicaRole::Mixed,
            base_url: Some(self.base.clone()),
            grpc_target: None,
            status: EndpointStatus::Ready,
            status_detail: None,
            last_heartbeat_ms: now_ms(),
            lifecycle_state: Some(common::EndpointLifecycleState::Ready),
            render_fingerprint: None,
        };
        store
            .put(&key, serde_json::to_vec(&info)?, Some(TTL_MS))
            .await?;
        if previous.is_none() {
            tracing::info!(model_uid=%self.model_uid, model_name=%self.model_name, "registered XEngine endpoint");
        }
        if let Ok(resp) = self
            .client
            .get(format!("{}/metrics", self.base))
            .send()
            .await
        {
            if resp.status() == 200 {
                if let Ok(text) = resp.text().await {
                    let stats = common::parse_engine_metrics(
                        Some("xengine"),
                        &text,
                        &self.model_uid,
                        0,
                        now_ms(),
                    );
                    store
                        .put(&stats_key, serde_json::to_vec(&stats)?, Some(TTL_MS))
                        .await?;
                }
            }
        }
        Ok(true)
    }

    pub async fn register_model(&self, store: &dyn MetaStore) -> CliResult {
        let now = now_ms();
        let spec = common::ModelSpec {
            model_uid: self.model_uid.clone(),
            model_name: self.model_name.clone(),
            model_source: common::ModelSource::Local,
            model_path: None,
            engine_type: Some("xengine".into()),
            docker_image: None,
            config: std::env::var("NEBULA_XENGINE_TOKENIZER_MODE")
                .ok()
                .filter(|mode| mode == "deepseek_v41")
                .map(|mode| common::ModelConfig {
                    tokenizer_mode: Some(mode),
                    ..Default::default()
                }),
            labels: Default::default(),
            created_at_ms: now,
            updated_at_ms: now,
            created_by: Some(ATTACHED_XENGINE_NODE.into()),
        };
        control::put_model_spec(store, &self.model_uid, &spec)
            .await
            .map_err(|e| CliError::general(format!("failed to register XEngine model: {e}")))
    }

    pub async fn run(self, store: Arc<dyn MetaStore>) -> CliResult {
        loop {
            self.refresh(store.as_ref()).await?;
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::get, Json, Router};
    use std::sync::atomic::{AtomicBool, Ordering};

    #[tokio::test]
    async fn startup_requires_three_full_generations_and_uses_median() -> CliResult {
        use std::sync::atomic::AtomicUsize;
        assert_eq!(startup_median([3900, 7200, 4050]), 4050);
        assert_eq!(startup_median([7250, 3980, 6900]), 6900);
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let app = Router::new()
            .route("/ready", get(|| async { "ok" }))
            .route(
                "/v1/models",
                get(|| async {
                    Json(serde_json::json!({"data":[{"id":"chat","owned_by":"xengine"}]}))
                }),
            )
            .route(
                "/v1/chat/completions",
                axum::routing::post(move |Json(body): Json<serde_json::Value>| {
                    let count = counter.fetch_add(1, Ordering::SeqCst);
                    async move {
                        assert_eq!(body["model"], "chat");
                        assert_eq!(body["ignore_eos"], true);
                        assert_eq!(body["max_tokens"], 384);
                        let tokens = if count < 3 { 384 } else { 383 };
                        Json(serde_json::json!({"usage":{"completion_tokens":tokens}}))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let engine = Attachment::new(&format!("http://{}", listener.local_addr()?), "chat".into())?;
        let task = tokio::spawn(async move { axum::serve(listener, app).await });
        engine.startup_samples().await?;
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert!(engine.startup_samples().await.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 4);
        task.abort();
        Ok(())
    }

    #[tokio::test]
    async fn readiness_retries_one_dropped_connection_but_not_an_http_failure() -> CliResult {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let server = tokio::spawn(async move {
            for status in [
                None,
                Some("200 OK"),
                Some("503 Service Unavailable"),
                Some("200 OK"),
            ] {
                let (mut conn, _) = listener.accept().await?;
                let mut buf = [0; 1024];
                let mut used = 0;
                while !buf[..used].ends_with(b"\r\n\r\n") {
                    let n = conn.read(&mut buf[used..]).await?;
                    assert!(n > 0);
                    used += n;
                }
                assert_eq!(&buf[..10], b"GET /ready");
                if let Some(status) = status {
                    let reply = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    conn.write_all(reply.as_bytes()).await?;
                    conn.shutdown().await?;
                }
            }
            Ok::<_, std::io::Error>(())
        });
        let engine = Attachment::new(&base, "chat".into())?;
        assert_eq!(engine.probe_get("/ready").await?.0, 200);
        assert_eq!(engine.probe_get("/ready").await?.0, 503);
        assert_eq!(engine.probe_get("/ready").await?.0, 200);
        server.await.expect("probe server")?;
        assert!(engine.probe_get("/ready").await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn catalog_read_retries_truncated_body_once() -> CliResult {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let engine = Attachment::new(&format!("http://{}", listener.local_addr()?), "chat".into())?;
        let server = tokio::spawn(async move {
            for body in ["{", "{}"] {
                let (mut conn, _) = listener.accept().await?;
                let mut buf = [0; 1024];
                let mut used = 0;
                while !buf[..used].ends_with(b"\r\n\r\n") {
                    let n = conn.read(&mut buf[used..]).await?;
                    assert!(n > 0);
                    used += n;
                }
                conn.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{body}"
                    )
                    .as_bytes(),
                )
                .await?;
                conn.shutdown().await?;
            }
            Ok::<_, std::io::Error>(())
        });
        assert_eq!(engine.probe_get("/v1/models").await?.1, b"{}");
        server.await.expect("catalog server")?;
        Ok(())
    }

    #[tokio::test]
    async fn only_matching_ready_xengine_is_routable() -> CliResult {
        let ready = Arc::new(AtomicBool::new(false));
        let flag = ready.clone();
        let app = Router::new()
            .route(
                "/ready",
                get(move || async move {
                    if flag.load(Ordering::SeqCst) {
                        axum::http::StatusCode::OK
                    } else {
                        axum::http::StatusCode::SERVICE_UNAVAILABLE
                    }
                }),
            )
            .route(
                "/v1/models",
                get(|| async {
                    Json(serde_json::json!({"data":[{"id":"chat","owned_by":"xengine"}]}))
                }),
            )
            .route(
                "/metrics",
                get(|| async { "xengine:num_requests_waiting 3\n" }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let task = tokio::spawn(async move { axum::serve(listener, app).await });
        let store =
            meta::LocalMetaStore::with_storage(Arc::new(meta::NullStorage), Default::default())?;
        assert!(Attachment::new(&base, "foo/bar".into()).is_err());
        let slash_ok = Attachment::new_with_options(&base, "Qwen/Qwen3-32B".into(), true)
            .expect("vllm compat allows HuggingFace org/model names");
        assert_eq!(slash_ok.model_uid, "qwen-qwen3-32b");
        assert_eq!(slash_ok.model_name, "Qwen/Qwen3-32B");
        assert!(Attachment::new_with_options(&base, "Qwen/../bad".into(), true).is_err());
        let engine = Attachment::new(&base, "chat".into())?;
        assert!(!engine.refresh(&store).await?);
        ready.store(true, Ordering::SeqCst);
        assert!(
            !Attachment::new(&base, "wrong".into())?
                .refresh(&store)
                .await?
        );
        assert!(engine.refresh(&store).await?);
        assert!(store.get("/endpoints/chat/0").await?.is_some());
        let (bytes, _) = store
            .get("/stats/chat/0")
            .await?
            .ok_or_else(|| anyhow::anyhow!("missing stats"))?;
        assert_eq!(
            serde_json::from_slice::<common::EndpointStats>(&bytes)?.pending_requests,
            Some(3)
        );
        ready.store(false, Ordering::SeqCst);
        assert!(!engine.refresh(&store).await?);
        assert!(store.get("/endpoints/chat/0").await?.is_none());
        assert!(store.get("/stats/chat/0").await?.is_none());
        task.abort();
        Ok(())
    }

    #[tokio::test]
    async fn mixed_case_dotted_served_model_normalizes_uid_and_preserves_name() -> CliResult {
        let app = Router::new()
            .route("/ready", get(|| async { axum::http::StatusCode::OK }))
            .route(
                "/v1/models",
                get(|| async {
                    Json(serde_json::json!({
                        "data": [{"id": "Qwen3.8-Flash-Next-w8a8-mtp", "owned_by": "xengine"}]
                    }))
                }),
            )
            .route(
                "/metrics",
                get(|| async { "xengine:num_requests_waiting 1\n" }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let task = tokio::spawn(async move { axum::serve(listener, app).await });
        let store =
            meta::LocalMetaStore::with_storage(Arc::new(meta::NullStorage), Default::default())?;

        assert!(Attachment::new(&base, "foo/bar".into()).is_err());
        let slash_ok = Attachment::new_with_options(&base, "Qwen/Qwen3-32B".into(), true)
            .expect("vllm compat allows HuggingFace org/model names");
        assert_eq!(slash_ok.model_uid, "qwen-qwen3-32b");
        assert_eq!(slash_ok.model_name, "Qwen/Qwen3-32B");
        assert!(Attachment::new_with_options(&base, "Qwen/../bad".into(), true).is_err());
        assert!(Attachment::new(&base, "".into()).is_err());
        assert!(Attachment::new(&base, "-bad".into()).is_err());
        assert!(Attachment::new(&base, "bad space".into()).is_err());

        let engine = Attachment::new(&base, "Qwen3.8-Flash-Next-w8a8-mtp".into())?;
        assert_eq!(engine.model_uid, "qwen3-8-flash-next-w8a8-mtp");
        assert_eq!(engine.model_name, "Qwen3.8-Flash-Next-w8a8-mtp");

        engine.register_model(&store).await?;
        assert!(engine.refresh(&store).await?);

        let (spec_bytes, _) = store
            .get("/models/qwen3-8-flash-next-w8a8-mtp/spec")
            .await?
            .ok_or_else(|| anyhow::anyhow!("missing spec"))?;
        let spec: common::ModelSpec = serde_json::from_slice(&spec_bytes)?;
        assert_eq!(spec.model_uid, "qwen3-8-flash-next-w8a8-mtp");
        assert_eq!(spec.model_name, "Qwen3.8-Flash-Next-w8a8-mtp");

        assert!(store
            .get("/endpoints/qwen3-8-flash-next-w8a8-mtp/0")
            .await?
            .is_some());
        task.abort();
        Ok(())
    }
}
