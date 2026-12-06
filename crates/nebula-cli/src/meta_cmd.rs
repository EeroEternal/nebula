use anyhow::Result;
use nebula_meta::{MetaStore, MetaStoreHandle};
use reqwest::Client;
use serde::{Deserialize, Serialize};

use crate::args::{MetaCommand, OutputFormat};

#[derive(Debug, Serialize, Deserialize)]
pub struct RaftPeerStatus {
    pub endpoint: String,
    pub reachable: bool,
    pub id: Option<u64>,
    pub state: Option<String>,
    pub current_term: Option<u64>,
    pub current_leader: Option<u64>,
    pub last_log_index: Option<u64>,
    pub last_applied: Option<u64>,
    pub error: Option<String>,
}

pub async fn query_raft_status(client: &Client, endpoints: &[String]) -> Vec<RaftPeerStatus> {
    let mut results = Vec::new();
    for ep in endpoints {
        let http_base = if let Some(rest) = ep.strip_prefix("nebula+https://") {
            format!("https://{}", rest.trim_end_matches('/'))
        } else if let Some(rest) = ep.strip_prefix("nebula://") {
            format!("http://{}", rest.trim_end_matches('/'))
        } else {
            continue;
        };
        let url = format!("{http_base}/v1/raft/metrics");
        match client
            .get(&url)
            .timeout(std::time::Duration::from_secs(3))
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {
                match resp.json::<serde_json::Value>().await {
                    Ok(v) => results.push(RaftPeerStatus {
                        endpoint: ep.clone(),
                        reachable: true,
                        id: v["id"].as_u64(),
                        state: v["state"].as_str().map(str::to_string),
                        current_term: v["current_term"].as_u64(),
                        current_leader: v["current_leader"].as_u64(),
                        last_log_index: v["last_log_index"].as_u64(),
                        last_applied: v["last_applied"].as_u64(),
                        error: None,
                    }),
                    Err(e) => results.push(RaftPeerStatus {
                        endpoint: ep.clone(),
                        reachable: true,
                        id: None,
                        state: Some("standalone".to_string()),
                        current_term: None,
                        current_leader: None,
                        last_log_index: None,
                        last_applied: None,
                        error: Some(format!("invalid raft metrics json: {e}")),
                    }),
                }
            }
            Ok(resp) => results.push(RaftPeerStatus {
                endpoint: ep.clone(),
                reachable: true,
                id: None,
                state: Some("standalone-or-proxy".to_string()),
                current_term: None,
                current_leader: None,
                last_log_index: None,
                last_applied: None,
                error: Some(format!("HTTP {} (not in Raft mode)", resp.status())),
            }),
            Err(e) => results.push(RaftPeerStatus {
                endpoint: ep.clone(),
                reachable: false,
                id: None,
                state: None,
                current_term: None,
                current_leader: None,
                last_log_index: None,
                last_applied: None,
                error: Some(e.to_string()),
            }),
        }
    }
    results
}

pub async fn run_meta_command(
    subcommand: MetaCommand,
    endpoints: &[String],
    client: &Client,
    output: OutputFormat,
) -> Result<()> {
    match subcommand {
        MetaCommand::RaftStatus => {
            let statuses = query_raft_status(client, endpoints).await;
            if output == OutputFormat::Json {
                println!("{}", serde_json::to_string_pretty(&statuses)?);
                return Ok(());
            }
            println!("\n=== Nebula Meta Raft Status ===\n");
            if statuses.is_empty() {
                println!(
                    "No `nebula://` endpoints configured (current: {:?}).",
                    endpoints
                );
                return Ok(());
            }
            println!(
                "{:<30} {:<10} {:<6} {:<12} {:<6} {:<8} {:<10}",
                "Endpoint", "Reachable", "ID", "State", "Term", "Leader", "Applied"
            );
            println!("{:-<90}", "");
            for s in &statuses {
                println!(
                    "{:<30} {:<10} {:<6} {:<12} {:<6} {:<8} {:<10}",
                    s.endpoint,
                    if s.reachable { "yes" } else { "NO" },
                    s.id.map(|v| v.to_string()).unwrap_or_else(|| "-".into()),
                    s.state.as_deref().unwrap_or("-"),
                    s.current_term
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "-".into()),
                    s.current_leader
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "-".into()),
                    s.last_applied
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "-".into()),
                );
                if let Some(err) = &s.error {
                    println!("  note: {err}");
                }
            }
            println!();
            Ok(())
        }
        MetaCommand::Get { key } => {
            let store = MetaStoreHandle::connect(endpoints).await?;
            match store.get(&key).await? {
                Some((bytes, rev)) => {
                    let text = String::from_utf8_lossy(&bytes).to_string();
                    let parsed_json = serde_json::from_slice::<serde_json::Value>(&bytes).ok();
                    if output == OutputFormat::Json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "found": true,
                                "key": key,
                                "revision": rev,
                                "value": parsed_json.unwrap_or(serde_json::Value::String(text)),
                            }))?
                        );
                    } else {
                        println!("Key:      {key}");
                        println!("Revision: {rev}");
                        if let Some(j) = parsed_json {
                            println!("{}", serde_json::to_string_pretty(&j)?);
                        } else {
                            println!("{text}");
                        }
                    }
                }
                None => {
                    if output == OutputFormat::Json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "found": false,
                                "key": key,
                            }))?
                        );
                    } else {
                        eprintln!("Key not found: {key}");
                    }
                    std::process::exit(1);
                }
            }
            Ok(())
        }
        MetaCommand::List { prefix, values } => {
            let store = MetaStoreHandle::connect(endpoints).await?;
            let (items, snap_rev) = store.list_prefix_snapshot(&prefix).await?;
            if output == OutputFormat::Json {
                let entries: Vec<serde_json::Value> = items
                    .into_iter()
                    .map(|(k, v, rev)| {
                        let mut obj = serde_json::json!({
                            "key": k,
                            "revision": rev,
                            "bytes": v.len(),
                        });
                        if values {
                            let val = serde_json::from_slice::<serde_json::Value>(&v)
                                .unwrap_or_else(|_| {
                                    serde_json::Value::String(
                                        String::from_utf8_lossy(&v).to_string(),
                                    )
                                });
                            obj["value"] = val;
                        }
                        obj
                    })
                    .collect();
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "prefix": prefix,
                        "snapshot_revision": snap_rev,
                        "count": entries.len(),
                        "items": entries,
                    }))?
                );
            } else {
                println!(
                    "\n=== Meta Keys (prefix='{}', snapshot_rev={}, count={}) ===\n",
                    prefix,
                    snap_rev,
                    items.len()
                );
                println!("{:<55} {:<10} {:<10}", "Key", "Revision", "Bytes");
                println!("{:-<78}", "");
                for (k, v, rev) in &items {
                    println!("{:<55} {:<10} {:<10}", k, rev, v.len());
                    if values {
                        println!("  {}", String::from_utf8_lossy(v));
                    }
                }
                println!();
            }
            Ok(())
        }
        MetaCommand::Put { key, value, ttl_ms } => {
            let store = MetaStoreHandle::connect(endpoints).await?;
            let rev = store.put(&key, value.into_bytes(), ttl_ms).await?;
            if output == OutputFormat::Json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "ok": true,
                        "key": key,
                        "revision": rev,
                    }))?
                );
            } else {
                println!("✓ Put '{}' (revision={})", key, rev);
            }
            Ok(())
        }
        MetaCommand::Delete { key } => {
            let store = MetaStoreHandle::connect(endpoints).await?;
            let rev = store.delete(&key).await?;
            if output == OutputFormat::Json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "ok": true,
                        "key": key,
                        "revision": rev,
                    }))?
                );
            } else {
                println!("✓ Deleted '{}' (revision={})", key, rev);
            }
            Ok(())
        }
    }
}
