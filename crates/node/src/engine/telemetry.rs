//! Optional local export. The scrape path never waits for the trace endpoint or disk.
use common::EndpointStats;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{path::Path, sync::OnceLock, time::Duration};
use tokio::sync::mpsc;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Shape {
    sequence: u64,
    ts_ms: u64,
    cached_len: u64,
    uncached_len: u64,
    output_len: u64,
    concurrency: u64,
    ttft_us: u64,
    decode_us: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Workload {
    schema: String,
    commit: Option<String>,
    instance: String,
    every: u64,
    samples: Vec<Shape>,
}

struct Job {
    base: String,
    stats: EndpointStats,
}

fn digest(s: &str) -> String {
    format!("{:x}", Sha256::digest(s.as_bytes()))
}

pub(super) fn enqueue(base: &str, stats: &EndpointStats) {
    static QUEUE: OnceLock<Option<mpsc::Sender<Job>>> = OnceLock::new();
    let queue = QUEUE.get_or_init(|| {
        let root = std::path::PathBuf::from(std::env::var_os("NEBULA_TELEMETRY_DIR")?);
        if !root.is_absolute() {
            tracing::warn!("NEBULA_TELEMETRY_DIR must be absolute");
            return None;
        }
        let (tx, mut rx) = mpsc::channel::<Job>(32);
        tokio::spawn(async move {
            let Ok(client) = reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(2))
                .build()
            else {
                tracing::warn!("telemetry client unavailable");
                return;
            };
            while let Some(job) = rx.recv().await {
                if crate::util::now_ms().saturating_sub(job.stats.last_updated_ms) > 2000 {
                    tracing::warn!("dropping stale telemetry scrape");
                    continue;
                }
                if let Err(err) = export(&client, &root, job).await {
                    tracing::warn!(kind = ?err.kind(), "telemetry snapshot failed");
                }
            }
        });
        Some(tx)
    });
    let Some(tx) = queue else {
        return;
    };
    if tx
        .try_send(Job {
            base: base.to_owned(),
            stats: stats.clone(),
        })
        .is_err()
    {
        tracing::warn!("telemetry queue unavailable, dropping snapshot");
    }
}

async fn fetch(client: &reqwest::Client, base: &str) -> Option<Workload> {
    let mut url = reqwest::Url::parse(base).ok()?;
    if url.host_str() != Some("127.0.0.1") || url.scheme() != "http" {
        return None;
    }
    url.set_path("/admin/workload");
    let mut res = client.get(url).send().await.ok()?.error_for_status().ok()?;
    let mut bytes = Vec::new();
    while let Some(chunk) = res.chunk().await.ok()? {
        if bytes.len() + chunk.len() > 131072 {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    let data: Workload = serde_json::from_slice(&bytes).ok()?;
    if data.schema != "xengine.workload.v1"
        || data.every == 0
        || data.instance.is_empty()
        || data.samples.len() > 256
        || !data.commit.as_ref().is_some_and(|s| {
            (7..=40).contains(&s.len()) && s.bytes().all(|c| c.is_ascii_hexdigit())
        })
    {
        return None;
    }
    Some(data)
}

async fn export(client: &reqwest::Client, root: &Path, job: Job) -> std::io::Result<()> {
    use tokio::{fs, io::AsyncWriteExt};
    let s = job.stats;
    let source = digest(&format!("{}:{}", s.model_uid, s.replica_id));
    let dir = root.join(&source);
    fs::create_dir_all(&dir).await?;
    let minute = s.last_updated_ms / 60000;
    let path = dir.join(format!("{:04}.json", minute % 1440));
    let existing = fs::read(&path)
        .await
        .ok()
        .and_then(|old| serde_json::from_slice::<serde_json::Value>(&old).ok())
        .and_then(|record| record["ts_ms"].as_u64());
    if existing.is_some_and(|t| t / 60000 >= minute) {
        return Ok(());
    }
    let trace = fetch(client, &job.base).await.map(|t| {
        serde_json::json!({
            "epoch": digest(&t.instance), "commit": t.commit, "every": t.every, "samples": t.samples
        })
    });
    let data = serde_json::json!({
        "schema": "nebula.telemetry.v1", "ts_ms": s.last_updated_ms,
        "source": source, "model": digest(&s.model_uid),
        "running": s.running_requests, "waiting": s.waiting_requests,
        "kv_usage": s.kv_cache_usage, "prefix_hit": s.prefix_cache_hit_rate,
        "preemptions": s.num_preemptions_total, "trace": trace,
    });
    let tmp = dir.join(format!(".{}-{}.tmp", std::process::id(), s.last_updated_ms));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .await?;
    let result = async {
        file.write_all(data.to_string().as_bytes()).await?;
        file.flush().await?;
        fs::rename(&tmp, path).await
    }
    .await;
    if result.is_err() {
        let _ = fs::remove_file(tmp).await;
    }
    tracing::debug!(
        has_trace = !data["trace"].is_null(),
        "telemetry export attempted"
    );
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bounded_private_export() -> anyhow::Result<()> {
        let root = std::env::temp_dir().join(format!("nebula-export-{}", std::process::id()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let golden: serde_json::Value =
            serde_json::from_str(include_str!("nebula-telemetry-v1.json"))?;
        let app = axum::Router::new().route(
            "/admin/workload",
            axum::routing::get(|| async {
                let samples = (1..=8)
                    .map(|i| {
                        serde_json::json!({
                            "sequence":i,"ts_ms":59000+i,"cached_len":10,"uncached_len":32768+i,
                            "output_len":2,"concurrency":2,"ttft_us":1000*i,"decode_us":100
                        })
                    })
                    .collect::<Vec<_>>();
                axum::Json(serde_json::json!({
                    "schema":"xengine.workload.v1","commit":"abcdef12","instance":"private-id",
                    "every":1,"samples":samples
                }))
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let client = reqwest::Client::builder().no_proxy().build()?;
        for t in [60000, 60001, 86460000] {
            export(
                &client,
                &root,
                Job {
                    base: base.clone(),
                    stats: EndpointStats {
                        model_uid: "secret-model".into(),
                        last_updated_ms: t,
                        waiting_requests: Some(3),
                        running_requests: Some(2),
                        kv_cache_usage: Some(0.5),
                        ..Default::default()
                    },
                },
            )
            .await?;
            let raw =
                tokio::fs::read_to_string(root.join(digest("secret-model:0")).join("0001.json"))
                    .await?;
            assert!(
                !raw.contains("secret-model")
                    && !raw.contains("private-id")
                    && !raw.contains("127.0.0.1")
            );
            let data: serde_json::Value = serde_json::from_str(&raw)?;
            if t == 60000 {
                assert_eq!(data, golden);
            }
            assert_eq!(data["ts_ms"], t / 60000 * 60000);
        }
        assert!(fetch(&client, "http://192.0.2.1").await.is_none());
        server.abort();
        tokio::fs::remove_dir_all(root).await?;
        Ok(())
    }
}
