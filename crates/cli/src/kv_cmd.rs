use clap::Subcommand;
use kv::{KvTier, NebulaKvClient};

use crate::args::OutputFormat;
use crate::error::{CliError, CliResult};

#[derive(Debug, Subcommand)]
pub enum KvCommand {
    /// Inspect Nebula KV Cache Manager capacity, hits, deduplication, and eviction stats
    Stats,
    /// Query how many prefix tokens are cached for a model across instances
    Lookup {
        /// Target model UID
        model_uid: String,
        /// Comma-separated token IDs (e.g. `1,2,3,...`)
        #[arg(long, value_delimiter = ',', required = true)]
        tokens: Vec<u32>,
    },
    /// Pin prefix chunks for an instance (`{model_uid}-{replica_id}`) with a TTL lease
    Pin {
        /// Target KV instance ID (e.g. `xengine-qwen-0`)
        instance_id: String,
        /// Comma-separated token IDs to pin
        #[arg(long, value_delimiter = ',', required = true)]
        tokens: Vec<u32>,
        /// Optional tier filter (`L1Dram` or `L2Disk`)
        #[arg(long)]
        tier: Option<String>,
        /// Optional pin lease TTL in seconds (30..=1800)
        #[arg(long)]
        ttl_sec: Option<u64>,
    },
    /// Explicitly unpin prefix chunks for an instance
    Unpin {
        /// Target KV instance ID (e.g. `xengine-qwen-0`)
        instance_id: String,
        /// Comma-separated token IDs to unpin
        #[arg(long, value_delimiter = ',', required = true)]
        tokens: Vec<u32>,
    },
    /// Clear cached KV chunks for an instance (optionally restricted to one tier)
    Clear {
        /// Target KV instance ID (e.g. `xengine-qwen-0`)
        instance_id: String,
        /// Optional tier filter (`L1Dram` or `L2Disk`)
        #[arg(long)]
        tier: Option<String>,
    },
}

fn parse_optional_tier(raw: Option<&str>) -> CliResult<Option<KvTier>> {
    match raw {
        None => Ok(None),
        Some(s) => KvTier::parse_loose(s).map(Some).ok_or_else(|| {
            CliError::general(format!(
                "invalid --tier '{s}': expected L1Dram (l1/dram) or L2Disk (l2/disk/nvme)"
            ))
        }),
    }
}

pub async fn run_kv_command(kv_url: &str, sub: KvCommand, output: OutputFormat) -> CliResult {
    let client = NebulaKvClient::new(kv_url)
        .map_err(|e| CliError::general(format!("invalid KV manager URL '{kv_url}': {e}")))?;

    match sub {
        KvCommand::Stats => {
            let stats = client.stats().await.map_err(CliError::general)?;
            match output {
                OutputFormat::Json => {
                    println!("{}", serde_json::to_string_pretty(&stats)?);
                }
                OutputFormat::Table => {
                    println!("Nebula KV Cache Manager ({})", client.base());
                    println!(
                        "  L1 DRAM:      {} / {} bytes ({} chunks)",
                        stats.l1_bytes, stats.l1_max_bytes, stats.l1_chunks
                    );
                    println!(
                        "  L2 Disk:      {} / {} bytes ({} chunks, {} recovered)",
                        stats.l2_bytes,
                        stats.l2_max_bytes,
                        stats.l2_chunks,
                        stats.l2_recovered_chunks
                    );
                    println!("  Pinned:       {} chunks", stats.pinned_chunks);
                    println!(
                        "  Dedup Hits:   {} | Shared Reads: {}",
                        stats.dedup_hit_total, stats.shared_get_hit_total
                    );
                    println!(
                        "  Gets:         L1={} L2={} miss={}",
                        stats.get_l1_hit_total, stats.get_l2_hit_total, stats.get_miss_total
                    );
                    println!(
                        "  Puts:         ok={} failed={}",
                        stats.put_ok_total, stats.put_failed_total
                    );
                    println!(
                        "  Evictions:    l1->l2={} drop={}",
                        stats.evict_l1_to_l2_total, stats.evict_drop_total
                    );
                }
            }
        }
        KvCommand::Lookup { model_uid, tokens } => {
            let resp = client
                .lookup(&model_uid, &tokens)
                .await
                .map_err(CliError::general)?;
            match output {
                OutputFormat::Json => {
                    println!("{}", serde_json::to_string_pretty(&resp)?);
                }
                OutputFormat::Table => {
                    println!(
                        "model={} matched_tokens={} instances={}",
                        resp.model_uid,
                        resp.matched_tokens,
                        resp.layout_info.len()
                    );
                    for (inst, (tier, matched)) in &resp.layout_info {
                        println!("  {inst:<28} tier={tier:<10} matched_tokens={matched}");
                    }
                }
            }
        }
        KvCommand::Pin {
            instance_id,
            tokens,
            tier,
            ttl_sec,
        } => {
            let parsed_tier = parse_optional_tier(tier.as_deref())?;
            let resp = client
                .pin(&instance_id, parsed_tier, &tokens, ttl_sec)
                .await
                .map_err(CliError::general)?;
            match output {
                OutputFormat::Json => {
                    println!("{}", serde_json::to_string_pretty(&resp)?);
                }
                OutputFormat::Table => {
                    println!(
                        "pinned instance={} num_tokens={} event_id={}",
                        instance_id, resp.num_tokens, resp.event_id
                    );
                }
            }
        }
        KvCommand::Unpin {
            instance_id,
            tokens,
        } => {
            let resp = client
                .unpin(&instance_id, &tokens)
                .await
                .map_err(CliError::general)?;
            match output {
                OutputFormat::Json => {
                    println!("{}", serde_json::to_string_pretty(&resp)?);
                }
                OutputFormat::Table => {
                    println!(
                        "unpinned instance={} num_tokens={} event_id={}",
                        instance_id, resp.num_tokens, resp.event_id
                    );
                }
            }
        }
        KvCommand::Clear { instance_id, tier } => {
            let parsed_tier = parse_optional_tier(tier.as_deref())?;
            let resp = client
                .clear(&instance_id, parsed_tier)
                .await
                .map_err(CliError::general)?;
            match output {
                OutputFormat::Json => {
                    println!("{}", serde_json::to_string_pretty(&resp)?);
                }
                OutputFormat::Table => {
                    println!(
                        "cleared instance={} num_tokens={} event_id={}",
                        instance_id, resp.num_tokens, resp.event_id
                    );
                }
            }
        }
    }
    Ok(())
}
