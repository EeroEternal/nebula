use meta::{MetaStore, MetaStoreHandle};

use crate::args::{MetaCommand, OutputFormat};
use crate::error::{CliError, CliResult};

pub async fn run_meta_command(
    subcommand: MetaCommand,
    endpoints: &[String],
    output: OutputFormat,
) -> CliResult {
    match subcommand {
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
                    Ok(())
                }
                None => Err(CliError::not_found(
                    format!("key not found: {key}"),
                    Some("Run `nebula meta list /` to inspect available keys.".into()),
                )),
            }
        }
        MetaCommand::List {
            prefix,
            values,
            limit,
        } => {
            let store = MetaStoreHandle::connect(endpoints).await?;
            let (mut items, snap_rev) = store.list_prefix_snapshot(&prefix).await?;
            let total = items.len();
            if let Some(max) = limit {
                items.truncate(max);
            }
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
                        "total": total,
                        "returned": entries.len(),
                        "items": entries,
                    }))?
                );
            } else {
                println!(
                    "\n=== Meta Keys (prefix='{}', snapshot_rev={}, showing {}/{}) ===\n",
                    prefix,
                    snap_rev,
                    items.len(),
                    total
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
        MetaCommand::Put {
            key,
            value,
            ttl_ms,
            expected_revision,
            dry_run,
        } => {
            if dry_run {
                let preview = serde_json::json!({
                    "dry_run": true,
                    "action": if expected_revision.is_some() { "compare_and_swap" } else { "put" },
                    "key": key,
                    "bytes": value.len(),
                    "ttl_ms": ttl_ms,
                    "expected_revision": expected_revision,
                });
                if output == OutputFormat::Json {
                    println!("{}", serde_json::to_string_pretty(&preview)?);
                } else {
                    println!(
                        "[DRY-RUN] Would write key '{}' ({} bytes)",
                        key,
                        value.len()
                    );
                }
                return Ok(());
            }

            let store = MetaStoreHandle::connect(endpoints).await?;
            let rev = if let Some(exp_rev) = expected_revision {
                let (ok, cur_rev) = store
                    .compare_and_swap(&key, exp_rev, value.into_bytes())
                    .await?;
                if !ok {
                    return Err(CliError::conflict(
                        format!(
                            "CAS failed for '{key}': expected revision {exp_rev}, current revision {cur_rev}"
                        ),
                        Some("Re-read the key with `nebula meta get --json` and retry.".into()),
                    ));
                }
                cur_rev
            } else {
                store.put(&key, value.into_bytes(), ttl_ms).await?
            };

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
                println!("Put '{}' (revision={})", key, rev);
            }
            Ok(())
        }
        MetaCommand::Delete { key, dry_run } => {
            if dry_run {
                let preview = serde_json::json!({
                    "dry_run": true,
                    "action": "delete",
                    "key": key,
                });
                if output == OutputFormat::Json {
                    println!("{}", serde_json::to_string_pretty(&preview)?);
                } else {
                    println!("[DRY-RUN] Would delete key '{}'", key);
                }
                return Ok(());
            }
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
                println!("Deleted '{}' (revision={})", key, rev);
            }
            Ok(())
        }
    }
}
