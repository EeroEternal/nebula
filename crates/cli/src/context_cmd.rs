use std::collections::BTreeMap;
use std::path::PathBuf;

use clap::Subcommand;
use serde::{Deserialize, Serialize};

use crate::args::OutputFormat;
use crate::error::{CliError, CliResult};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ClusterContext {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta_endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub router_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduler_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observe_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ContextFile {
    #[serde(default)]
    pub current: Option<String>,
    #[serde(default)]
    pub contexts: BTreeMap<String, ClusterContext>,
}

#[derive(Debug, Subcommand)]
pub enum ContextCommand {
    /// List all saved cluster contexts
    List,
    /// Show the currently active context
    Current,
    /// Create or update a named cluster context
    Set {
        /// Context name (e.g. `local`, `staging`, `prod`)
        name: String,
        #[arg(long)]
        meta_endpoint: Option<String>,
        #[arg(long)]
        gateway_url: Option<String>,
        #[arg(long)]
        router_url: Option<String>,
        #[arg(long)]
        scheduler_url: Option<String>,
        #[arg(long)]
        observe_url: Option<String>,
        #[arg(long)]
        token: Option<String>,
    },
    /// Switch the active cluster context
    Use {
        /// Context name
        name: String,
    },
    /// Delete a saved cluster context
    Delete {
        /// Context name
        name: String,
    },
}

pub fn context_file_path() -> PathBuf {
    if let Ok(explicit) = std::env::var("NEBULA_CONTEXT_FILE") {
        if !explicit.trim().is_empty() {
            return PathBuf::from(explicit);
        }
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home)
        .join(".config")
        .join("nebula")
        .join("contexts.json")
}

pub fn load_context_file() -> ContextFile {
    let path = context_file_path();
    let Ok(bytes) = std::fs::read(&path) else {
        return ContextFile::default();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

pub fn load_active_context() -> Option<ClusterContext> {
    let cf = load_context_file();
    let name = cf.current?;
    cf.contexts.get(&name).cloned()
}

fn save_context_file(cf: &ContextFile) -> CliResult {
    let path = context_file_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(cf)?;
    std::fs::write(&path, bytes)?;
    Ok(())
}

pub fn run_context_command(subcommand: ContextCommand, output: OutputFormat) -> CliResult {
    let mut cf = load_context_file();
    match subcommand {
        ContextCommand::List => {
            if output == OutputFormat::Json {
                println!("{}", serde_json::to_string_pretty(&cf)?);
                return Ok(());
            }
            println!("\n=== Nebula Contexts ({}) ===\n", cf.contexts.len());
            if cf.contexts.is_empty() {
                println!(
                    "No contexts configured. Use `nebula context set <name> --meta-endpoint ...`."
                );
                return Ok(());
            }
            println!(
                "{:<2} {:<16} {:<32} {:<24}",
                "", "Name", "Meta Endpoint", "Gateway URL"
            );
            println!("{:-<78}", "");
            for (name, ctx) in &cf.contexts {
                let mark = if cf.current.as_deref() == Some(name.as_str()) {
                    "*"
                } else {
                    " "
                };
                println!(
                    "{:<2} {:<16} {:<32} {:<24}",
                    mark,
                    name,
                    ctx.meta_endpoint.as_deref().unwrap_or("-"),
                    ctx.gateway_url.as_deref().unwrap_or("-"),
                );
            }
            println!();
        }
        ContextCommand::Current => {
            let active = cf
                .current
                .as_ref()
                .and_then(|n| cf.contexts.get(n).map(|c| (n, c)));
            if output == OutputFormat::Json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "current": cf.current,
                        "context": active.map(|(_, c)| c),
                    }))?
                );
            } else if let Some((name, _)) = active {
                println!("{name}");
            } else {
                println!("(none)");
            }
        }
        ContextCommand::Set {
            name,
            meta_endpoint,
            gateway_url,
            router_url,
            scheduler_url,
            observe_url,
            token,
        } => {
            let entry = cf.contexts.entry(name.clone()).or_default();
            if meta_endpoint.is_some() {
                entry.meta_endpoint = meta_endpoint;
            }
            if gateway_url.is_some() {
                entry.gateway_url = gateway_url;
            }
            if router_url.is_some() {
                entry.router_url = router_url;
            }
            if scheduler_url.is_some() {
                entry.scheduler_url = scheduler_url;
            }
            if observe_url.is_some() {
                entry.observe_url = observe_url;
            }
            if token.is_some() {
                entry.token = token;
            }
            if cf.current.is_none() {
                cf.current = Some(name.clone());
            }
            save_context_file(&cf)?;
            if output == OutputFormat::Json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "ok": true,
                        "name": name,
                        "current": cf.current,
                    }))?
                );
            } else {
                println!("✓ Saved context '{name}'");
            }
        }
        ContextCommand::Use { name } => {
            if !cf.contexts.contains_key(&name) {
                return Err(CliError::not_found(
                    format!("context not found: {name}"),
                    Some("Run `nebula context list` to see available contexts.".into()),
                ));
            }
            cf.current = Some(name.clone());
            save_context_file(&cf)?;
            if output == OutputFormat::Json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "ok": true,
                        "current": name,
                    }))?
                );
            } else {
                println!("✓ Switched active context to '{name}'");
            }
        }
        ContextCommand::Delete { name } => {
            if cf.contexts.remove(&name).is_none() {
                return Err(CliError::not_found(
                    format!("context not found: {name}"),
                    None,
                ));
            }
            if cf.current.as_deref() == Some(name.as_str()) {
                cf.current = cf.contexts.keys().next().cloned();
            }
            save_context_file(&cf)?;
            if output == OutputFormat::Json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "ok": true,
                        "deleted": name,
                        "current": cf.current,
                    }))?
                );
            } else {
                println!("✓ Deleted context '{name}'");
            }
        }
    }
    Ok(())
}
