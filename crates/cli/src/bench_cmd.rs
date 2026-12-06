use std::sync::Arc;
use std::time::Instant;

use futures_util::StreamExt;
use reqwest::Client;
use tokio::sync::Semaphore;

use crate::args::OutputFormat;
use crate::client::auth;
use crate::error::CliResult;

fn percentile(sorted: &[f64], p: f64) -> Option<f64> {
    if sorted.is_empty() {
        return None;
    }
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted.get(idx.min(sorted.len() - 1)).copied()
}

#[allow(clippy::too_many_arguments)]
pub async fn run_benchmark(
    client: &Client,
    gateway_url: &str,
    token: Option<&String>,
    model: &str,
    prompt: &str,
    requests: usize,
    concurrency: usize,
    max_tokens: u32,
    output: OutputFormat,
) -> CliResult {
    let url = format!("{}/v1/chat/completions", gateway_url.trim_end_matches('/'));
    let sem = Arc::new(Semaphore::new(concurrency.max(1)));
    let started = Instant::now();

    let mut handles = Vec::with_capacity(requests);
    for _ in 0..requests {
        let sem = sem.clone();
        let client = client.clone();
        let url = url.clone();
        let token = token.cloned();
        let model = model.to_string();
        let prompt = prompt.to_string();

        handles.push(tokio::spawn(async move {
            let _permit = sem.acquire_owned().await.ok();
            let req_start = Instant::now();
            let body = serde_json::json!({
                "model": model,
                "messages": [{"role": "user", "content": prompt}],
                "max_tokens": max_tokens,
                "stream": true,
            });
            let resp = match auth(client.post(&url), token.as_ref())
                .json(&body)
                .send()
                .await
            {
                Ok(r) if r.status().is_success() => r,
                Ok(r) => return Err(format!("HTTP {}", r.status())),
                Err(e) => return Err(e.to_string()),
            };

            let mut ttft_ms: Option<f64> = None;
            let mut token_chunks: usize = 0;
            let mut stream = resp.bytes_stream();
            while let Some(chunk) = stream.next().await {
                let bytes = match chunk {
                    Ok(b) => b,
                    Err(e) => return Err(e.to_string()),
                };
                let text = String::from_utf8_lossy(&bytes);
                for line in text.lines() {
                    let Some(data) = line.strip_prefix("data:") else {
                        continue;
                    };
                    let data = data.trim();
                    if data.is_empty() || data == "[DONE]" {
                        continue;
                    }
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(data) {
                        if v["choices"][0]["delta"]["content"]
                            .as_str()
                            .is_some_and(|s| !s.is_empty())
                        {
                            if ttft_ms.is_none() {
                                ttft_ms = Some(req_start.elapsed().as_secs_f64() * 1000.0);
                            }
                            token_chunks += 1;
                        }
                    }
                }
            }
            let e2e_ms = req_start.elapsed().as_secs_f64() * 1000.0;
            let ttft = ttft_ms.unwrap_or(e2e_ms);
            let tpot_ms = if token_chunks > 1 {
                Some((e2e_ms - ttft).max(0.0) / (token_chunks - 1) as f64)
            } else {
                None
            };
            Ok((ttft, tpot_ms, e2e_ms, token_chunks))
        }));
    }

    let mut ttfts = Vec::new();
    let mut tpots = Vec::new();
    let mut e2es = Vec::new();
    let mut total_tokens = 0usize;
    let mut failed = 0usize;

    for h in handles {
        match h.await {
            Ok(Ok((ttft, tpot, e2e, toks))) => {
                ttfts.push(ttft);
                if let Some(t) = tpot {
                    tpots.push(t);
                }
                e2es.push(e2e);
                total_tokens += toks;
            }
            _ => failed += 1,
        }
    }

    let wall_secs = started.elapsed().as_secs_f64().max(1e-6);
    ttfts.sort_by(f64::total_cmp);
    tpots.sort_by(f64::total_cmp);
    e2es.sort_by(f64::total_cmp);

    let report = serde_json::json!({
        "model": model,
        "requests": requests,
        "concurrency": concurrency,
        "succeeded": ttfts.len(),
        "failed": failed,
        "wall_seconds": wall_secs,
        "qps": ttfts.len() as f64 / wall_secs,
        "output_tokens_per_sec": total_tokens as f64 / wall_secs,
        "ttft_ms": {
            "p50": percentile(&ttfts, 0.50),
            "p95": percentile(&ttfts, 0.95),
            "p99": percentile(&ttfts, 0.99),
        },
        "tpot_ms": {
            "p50": percentile(&tpots, 0.50),
            "p95": percentile(&tpots, 0.95),
            "p99": percentile(&tpots, 0.99),
        },
        "e2e_ms": {
            "p50": percentile(&e2es, 0.50),
            "p95": percentile(&e2es, 0.95),
            "p99": percentile(&e2es, 0.99),
        }
    });

    if output == OutputFormat::Json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    let fmt = |v: &serde_json::Value| {
        v.as_f64()
            .map(|x| format!("{x:.1}"))
            .unwrap_or_else(|| "-".into())
    };
    println!("\n=== Nebula Benchmark ({model}) ===\n");
    println!(
        "Requests: {}/{} ok ({} failed) | Concurrency: {} | Wall: {:.2}s | QPS: {:.2} | Out tok/s: {:.1}",
        ttfts.len(),
        requests,
        failed,
        concurrency,
        wall_secs,
        report["qps"].as_f64().unwrap_or(0.0),
        report["output_tokens_per_sec"].as_f64().unwrap_or(0.0),
    );
    println!(
        "TTFT (ms): p50={} p95={} p99={}",
        fmt(&report["ttft_ms"]["p50"]),
        fmt(&report["ttft_ms"]["p95"]),
        fmt(&report["ttft_ms"]["p99"]),
    );
    println!(
        "TPOT (ms): p50={} p95={} p99={}",
        fmt(&report["tpot_ms"]["p50"]),
        fmt(&report["tpot_ms"]["p95"]),
        fmt(&report["tpot_ms"]["p99"]),
    );
    println!(
        "E2E  (ms): p50={} p95={} p99={}\n",
        fmt(&report["e2e_ms"]["p50"]),
        fmt(&report["e2e_ms"]["p95"]),
        fmt(&report["e2e_ms"]["p99"]),
    );
    Ok(())
}
