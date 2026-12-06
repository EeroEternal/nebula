use std::io::Write;

use common::{EndpointInfo, ModelDeployment, ModelLoadRequest, NodeStatus};
use meta::{MetaStore, MetaStoreHandle};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, BufReader};

use crate::client::auth;
use crate::error::CliResult;
use crate::gitops_cmd::{compute_plan, parse_manifest_str};
use crate::observe::probe_http;

#[derive(Debug, Clone)]
pub struct McpContext {
    pub meta_endpoints: Vec<String>,
    pub gateway_url: String,
    pub router_url: String,
    pub scheduler_url: String,
    pub token: Option<String>,
    pub client: Client,
}

#[derive(Debug, Deserialize)]
struct JsonRpcRequest {
    #[allow(dead_code)]
    jsonrpc: Option<String>,
    #[serde(default)]
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Debug, Serialize)]
struct JsonRpcResponse {
    jsonrpc: &'static str,
    id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<JsonRpcError>,
}

#[derive(Debug, Serialize)]
struct JsonRpcError {
    code: i64,
    message: String,
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "nebula_observe_doctor",
            "description": "Probe MetaStore, Gateway, Router, and Scheduler health endpoints and return a cluster diagnostic report.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true, "destructiveHint": false }
        },
        {
            "name": "nebula_observe_overview",
            "description": "Summarize registered GPU nodes, deployments, active endpoints, and component health.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true, "destructiveHint": false }
        },
        {
            "name": "nebula_capacity",
            "description": "Compute GPU count, total VRAM, used VRAM, and free VRAM headroom across registered nodes.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true, "destructiveHint": false }
        },
        {
            "name": "nebula_node_list",
            "description": "List all GPU nodes registered in MetaStore (/nodes/*/status).",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true, "destructiveHint": false }
        },
        {
            "name": "nebula_endpoint_list",
            "description": "List all active inference endpoints registered in MetaStore (/endpoints/).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "model_uid": { "type": "string", "description": "Optional model UID filter." }
                },
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true, "destructiveHint": false }
        },
        {
            "name": "nebula_model_list",
            "description": "List all model deployments in MetaStore (/deployments/).",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true, "destructiveHint": false }
        },
        {
            "name": "nebula_meta_get",
            "description": "Read a single key from Nebula MetaStore.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "key": { "type": "string", "description": "Exact MetaStore key, e.g. /deployments/qwen" }
                },
                "required": ["key"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true, "destructiveHint": false }
        },
        {
            "name": "nebula_meta_list",
            "description": "List keys under a prefix in Nebula MetaStore.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "prefix": { "type": "string", "description": "Key prefix, e.g. /pools/ or /deployments/" }
                },
                "required": ["prefix"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true, "destructiveHint": false }
        },
        {
            "name": "nebula_meta_raft_status",
            "description": "Query Raft consensus status (leader, term, log index, ephemeral writes) on configured MetaStore HTTP endpoints.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true, "destructiveHint": false }
        },
        {
            "name": "nebula_plan",
            "description": "Dry-run diff a declarative YAML/JSON ClusterManifest against live MetaStore state and run GPU/VRAM capacity pre-checks.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "manifest": { "type": "string", "description": "YAML or JSON ClusterManifest content." }
                },
                "required": ["manifest"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true, "destructiveHint": false }
        },
        {
            "name": "nebula_model_load",
            "description": "Load a model deployment via Gateway Platform API. Set dry_run=true first to preview.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "payload": { "type": "object", "description": "ModelLoadRequest JSON object." },
                    "dry_run": { "type": "boolean", "default": false, "description": "If true, validate and preview without mutating cluster state." },
                    "idempotency_key": { "type": "string", "description": "Optional Idempotency-Key header." }
                },
                "required": ["payload"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false }
        },
        {
            "name": "nebula_model_scale",
            "description": "Scale a model deployment's desired replica count via Gateway Platform API.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "model_uid": { "type": "string" },
                    "replicas": { "type": "integer", "minimum": 0 },
                    "dry_run": { "type": "boolean", "default": false }
                },
                "required": ["model_uid", "replicas"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false }
        },
        {
            "name": "nebula_model_stop",
            "description": "Stop a running model deployment via Gateway Platform API.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "model_uid": { "type": "string" },
                    "dry_run": { "type": "boolean", "default": false }
                },
                "required": ["model_uid"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": true }
        },
        {
            "name": "nebula_drain_node",
            "description": "Drain a GPU node so no new traffic/placements land on it.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "node_id": { "type": "string" },
                    "dry_run": { "type": "boolean", "default": false }
                },
                "required": ["node_id"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": true }
        }
    ])
}

async fn execute_tool(ctx: &McpContext, name: &str, args: &Value) -> Result<Value, String> {
    match name {
        "nebula_observe_doctor" => {
            let meta_ok = MetaStoreHandle::connect(&ctx.meta_endpoints).await.is_ok();
            let gw = probe_http(
                &ctx.client,
                "gateway",
                &format!("{}/healthz", ctx.gateway_url.trim_end_matches('/')),
            )
            .await;
            let rt = probe_http(
                &ctx.client,
                "router",
                &format!("{}/healthz", ctx.router_url.trim_end_matches('/')),
            )
            .await;
            let sc = probe_http(
                &ctx.client,
                "scheduler",
                &format!("{}/healthz", ctx.scheduler_url.trim_end_matches('/')),
            )
            .await;
            Ok(json!({
                "meta": { "endpoints": ctx.meta_endpoints, "healthy": meta_ok },
                "gateway": { "url": gw.url, "healthy": gw.healthy, "status_code": gw.status_code, "detail": gw.detail },
                "router": { "url": rt.url, "healthy": rt.healthy, "status_code": rt.status_code, "detail": rt.detail },
                "scheduler": { "url": sc.url, "healthy": sc.healthy, "status_code": sc.status_code, "detail": sc.detail },
                "overall_healthy": meta_ok && gw.healthy && sc.healthy,
            }))
        }
        "nebula_observe_overview" => {
            let store = MetaStoreHandle::connect(&ctx.meta_endpoints)
                .await
                .map_err(|e| format!("meta connect failed: {e}"))?;
            let nodes = store
                .list_prefix("/nodes/")
                .await
                .unwrap_or_default()
                .into_iter()
                .filter(|(k, _, _)| k.ends_with("/status"))
                .filter_map(|(_, v, _)| serde_json::from_slice::<NodeStatus>(&v).ok())
                .collect::<Vec<_>>();
            let deployments = store
                .list_prefix("/deployments/")
                .await
                .unwrap_or_default()
                .into_iter()
                .filter_map(|(_, v, _)| serde_json::from_slice::<ModelDeployment>(&v).ok())
                .collect::<Vec<_>>();
            let endpoints = store
                .list_prefix("/endpoints/")
                .await
                .unwrap_or_default()
                .into_iter()
                .filter_map(|(_, v, _)| serde_json::from_slice::<EndpointInfo>(&v).ok())
                .collect::<Vec<_>>();
            let total_gpus: usize = nodes.iter().map(|n| n.gpus.len()).sum();
            Ok(json!({
                "node_count": nodes.len(),
                "total_gpus": total_gpus,
                "deployment_count": deployments.len(),
                "endpoint_count": endpoints.len(),
                "deployments": deployments.iter().map(|d| json!({
                    "model_uid": d.model_uid,
                    "desired_state": d.desired_state,
                    "replicas": d.replicas,
                })).collect::<Vec<_>>(),
            }))
        }
        "nebula_capacity" => {
            let store = MetaStoreHandle::connect(&ctx.meta_endpoints)
                .await
                .map_err(|e| format!("meta connect failed: {e}"))?;
            let mut total_gpus = 0usize;
            let mut total_vram_mb = 0u64;
            let mut used_vram_mb = 0u64;
            let mut per_node = Vec::new();
            for (k, v, _) in store.list_prefix("/nodes/").await.unwrap_or_default() {
                if !k.ends_with("/status") {
                    continue;
                }
                if let Ok(ns) = serde_json::from_slice::<NodeStatus>(&v) {
                    let n_total: u64 = ns.gpus.iter().map(|g| g.memory_total_mb).sum();
                    let n_used: u64 = ns.gpus.iter().map(|g| g.memory_used_mb).sum();
                    total_gpus += ns.gpus.len();
                    total_vram_mb = total_vram_mb.saturating_add(n_total);
                    used_vram_mb = used_vram_mb.saturating_add(n_used);
                    per_node.push(json!({
                        "node_id": ns.node_id,
                        "gpu_count": ns.gpus.len(),
                        "total_vram_mb": n_total,
                        "used_vram_mb": n_used,
                        "free_vram_mb": n_total.saturating_sub(n_used),
                    }));
                }
            }
            Ok(json!({
                "total_gpus": total_gpus,
                "total_vram_mb": total_vram_mb,
                "used_vram_mb": used_vram_mb,
                "free_vram_mb": total_vram_mb.saturating_sub(used_vram_mb),
                "nodes": per_node,
            }))
        }
        "nebula_node_list" => {
            let store = MetaStoreHandle::connect(&ctx.meta_endpoints)
                .await
                .map_err(|e| format!("meta connect failed: {e}"))?;
            let nodes: Vec<NodeStatus> = store
                .list_prefix("/nodes/")
                .await
                .unwrap_or_default()
                .into_iter()
                .filter(|(k, _, _)| k.ends_with("/status"))
                .filter_map(|(_, v, _)| serde_json::from_slice::<NodeStatus>(&v).ok())
                .collect();
            Ok(json!({ "nodes": nodes }))
        }
        "nebula_endpoint_list" => {
            let filter_uid = args.get("model_uid").and_then(|v| v.as_str());
            let store = MetaStoreHandle::connect(&ctx.meta_endpoints)
                .await
                .map_err(|e| format!("meta connect failed: {e}"))?;
            let endpoints: Vec<EndpointInfo> = store
                .list_prefix("/endpoints/")
                .await
                .unwrap_or_default()
                .into_iter()
                .filter_map(|(_, v, _)| serde_json::from_slice::<EndpointInfo>(&v).ok())
                .filter(|ep| filter_uid.is_none_or(|uid| ep.model_uid == uid))
                .collect();
            Ok(json!({ "endpoints": endpoints }))
        }
        "nebula_model_list" => {
            let store = MetaStoreHandle::connect(&ctx.meta_endpoints)
                .await
                .map_err(|e| format!("meta connect failed: {e}"))?;
            let deployments: Vec<ModelDeployment> = store
                .list_prefix("/deployments/")
                .await
                .unwrap_or_default()
                .into_iter()
                .filter_map(|(_, v, _)| serde_json::from_slice::<ModelDeployment>(&v).ok())
                .collect();
            Ok(json!({ "models": deployments }))
        }
        "nebula_meta_get" => {
            let key = args
                .get("key")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "missing required parameter 'key'".to_string())?;
            let store = MetaStoreHandle::connect(&ctx.meta_endpoints)
                .await
                .map_err(|e| format!("meta connect failed: {e}"))?;
            match store.get(key).await.map_err(|e| e.to_string())? {
                Some((bytes, rev)) => {
                    let parsed = serde_json::from_slice::<Value>(&bytes).unwrap_or_else(|_| {
                        Value::String(String::from_utf8_lossy(&bytes).into_owned())
                    });
                    Ok(json!({ "found": true, "key": key, "revision": rev, "value": parsed }))
                }
                None => Ok(json!({ "found": false, "key": key })),
            }
        }
        "nebula_meta_list" => {
            let prefix = args
                .get("prefix")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "missing required parameter 'prefix'".to_string())?;
            let store = MetaStoreHandle::connect(&ctx.meta_endpoints)
                .await
                .map_err(|e| format!("meta connect failed: {e}"))?;
            let items: Vec<Value> = store
                .list_prefix(prefix)
                .await
                .map_err(|e| e.to_string())?
                .into_iter()
                .map(|(k, v, rev)| {
                    let parsed = serde_json::from_slice::<Value>(&v).unwrap_or_else(|_| {
                        Value::String(String::from_utf8_lossy(&v).into_owned())
                    });
                    json!({ "key": k, "revision": rev, "value": parsed })
                })
                .collect();
            Ok(json!({ "prefix": prefix, "count": items.len(), "items": items }))
        }
        "nebula_meta_raft_status" => {
            let mut nodes = Vec::new();
            for ep in &ctx.meta_endpoints {
                let http_base = ep
                    .replace("nebula://", "http://")
                    .trim_end_matches('/')
                    .to_string();
                let url = format!("{http_base}/v1/raft/metrics");
                match ctx.client.get(&url).send().await {
                    Ok(resp) if resp.status().is_success() => {
                        let body = resp.json::<Value>().await.unwrap_or_else(|_| json!({}));
                        nodes.push(json!({ "endpoint": ep, "reachable": true, "metrics": body }));
                    }
                    Ok(resp) => {
                        nodes.push(json!({ "endpoint": ep, "reachable": false, "status": resp.status().as_u16() }));
                    }
                    Err(e) => {
                        nodes.push(
                            json!({ "endpoint": ep, "reachable": false, "error": e.to_string() }),
                        );
                    }
                }
            }
            Ok(json!({ "nodes": nodes }))
        }
        "nebula_plan" => {
            let manifest_raw = args
                .get("manifest")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "missing required parameter 'manifest'".to_string())?;
            let manifest = parse_manifest_str(manifest_raw, None).map_err(|e| e.inner.message)?;
            let report = compute_plan(&manifest, &ctx.meta_endpoints)
                .await
                .map_err(|e| e.inner.message)?;
            serde_json::to_value(report).map_err(|e| e.to_string())
        }
        "nebula_model_load" => {
            let payload = args
                .get("payload")
                .ok_or_else(|| "missing required parameter 'payload'".to_string())?;
            let req: ModelLoadRequest = serde_json::from_value(payload.clone())
                .map_err(|e| format!("invalid ModelLoadRequest payload: {e}"))?;
            let dry_run = args
                .get("dry_run")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let url = format!(
                "{}/platform/v1/models/load",
                ctx.gateway_url.trim_end_matches('/')
            );
            if dry_run {
                return Ok(
                    json!({ "dry_run": true, "method": "POST", "url": url, "payload": req }),
                );
            }
            let mut builder = auth(ctx.client.post(&url), ctx.token.as_ref()).json(&req);
            if let Some(k) = args.get("idempotency_key").and_then(|v| v.as_str()) {
                builder = builder.header("Idempotency-Key", k);
            }
            let resp = builder.send().await.map_err(|e| e.to_string())?;
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            if !status.is_success() {
                return Err(format!("gateway returned {status}: {text}"));
            }
            Ok(serde_json::from_str(&text).unwrap_or_else(|_| json!({ "ok": true, "body": text })))
        }
        "nebula_model_scale" => {
            let uid = args
                .get("model_uid")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "missing required parameter 'model_uid'".to_string())?;
            let replicas = args
                .get("replicas")
                .and_then(|v| v.as_u64())
                .ok_or_else(|| "missing required parameter 'replicas'".to_string())?;
            let dry_run = args
                .get("dry_run")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let url = format!(
                "{}/platform/v1/deployments/{uid}/scale",
                ctx.gateway_url.trim_end_matches('/')
            );
            let body = json!({ "replicas": replicas });
            if dry_run {
                return Ok(
                    json!({ "dry_run": true, "method": "POST", "url": url, "payload": body }),
                );
            }
            let resp = auth(ctx.client.post(&url), ctx.token.as_ref())
                .json(&body)
                .send()
                .await
                .map_err(|e| e.to_string())?;
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            if !status.is_success() {
                return Err(format!("gateway returned {status}: {text}"));
            }
            Ok(serde_json::from_str(&text).unwrap_or_else(|_| json!({ "ok": true, "body": text })))
        }
        "nebula_model_stop" => {
            let uid = args
                .get("model_uid")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "missing required parameter 'model_uid'".to_string())?;
            let dry_run = args
                .get("dry_run")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let url = format!(
                "{}/platform/v1/models/{uid}/stop",
                ctx.gateway_url.trim_end_matches('/')
            );
            if dry_run {
                return Ok(json!({ "dry_run": true, "method": "POST", "url": url }));
            }
            let resp = auth(ctx.client.post(&url), ctx.token.as_ref())
                .send()
                .await
                .map_err(|e| e.to_string())?;
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            if !status.is_success() {
                return Err(format!("gateway returned {status}: {text}"));
            }
            Ok(serde_json::from_str(&text).unwrap_or_else(|_| json!({ "ok": true, "body": text })))
        }
        "nebula_drain_node" => {
            let node_id = args
                .get("node_id")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "missing required parameter 'node_id'".to_string())?;
            let dry_run = args
                .get("dry_run")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let url = format!(
                "{}/platform/v1/nodes/{node_id}/drain",
                ctx.gateway_url.trim_end_matches('/')
            );
            if dry_run {
                return Ok(json!({ "dry_run": true, "method": "POST", "url": url }));
            }
            let resp = auth(ctx.client.post(&url), ctx.token.as_ref())
                .send()
                .await
                .map_err(|e| e.to_string())?;
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            if !status.is_success() {
                return Err(format!("gateway returned {status}: {text}"));
            }
            Ok(serde_json::from_str(&text).unwrap_or_else(|_| json!({ "ok": true, "body": text })))
        }
        other => Err(format!("unknown tool '{other}'")),
    }
}

fn write_response(resp: &JsonRpcResponse) -> CliResult {
    let line = serde_json::to_string(resp)?;
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{line}")?;
    stdout.flush()?;
    Ok(())
}

/// Run the built-in MCP (Model Context Protocol) JSON-RPC 2.0 server over stdio.
pub async fn run_mcp_server(ctx: McpContext) -> CliResult {
    let stdin = tokio::io::stdin();
    let mut lines = BufReader::new(stdin).lines();

    while let Some(line) = lines.next_line().await? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req: JsonRpcRequest = match serde_json::from_str(trimmed) {
            Ok(r) => r,
            Err(e) => {
                write_response(&JsonRpcResponse {
                    jsonrpc: "2.0",
                    id: Value::Null,
                    result: None,
                    error: Some(JsonRpcError {
                        code: -32700,
                        message: format!("parse error: {e}"),
                    }),
                })?;
                continue;
            }
        };

        // Notifications have no `id` and require no response.
        let Some(id) = req.id else {
            continue;
        };

        let resp = match req.method.as_str() {
            "initialize" => JsonRpcResponse {
                jsonrpc: "2.0",
                id,
                result: Some(json!({
                    "protocolVersion": "2024-11-05",
                    "capabilities": {
                        "tools": {}
                    },
                    "serverInfo": {
                        "name": "nebula",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                })),
                error: None,
            },
            "ping" => JsonRpcResponse {
                jsonrpc: "2.0",
                id,
                result: Some(json!({})),
                error: None,
            },
            "tools/list" => JsonRpcResponse {
                jsonrpc: "2.0",
                id,
                result: Some(json!({
                    "tools": tool_definitions()
                })),
                error: None,
            },
            "tools/call" => {
                let tool_name = req
                    .params
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let tool_args = req
                    .params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                match execute_tool(&ctx, tool_name, &tool_args).await {
                    Ok(val) => JsonRpcResponse {
                        jsonrpc: "2.0",
                        id,
                        result: Some(json!({
                            "content": [{
                                "type": "text",
                                "text": serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string())
                            }],
                            "isError": false
                        })),
                        error: None,
                    },
                    Err(msg) => JsonRpcResponse {
                        jsonrpc: "2.0",
                        id,
                        result: Some(json!({
                            "content": [{
                                "type": "text",
                                "text": msg
                            }],
                            "isError": true
                        })),
                        error: None,
                    },
                }
            }
            other => JsonRpcResponse {
                jsonrpc: "2.0",
                id,
                result: None,
                error: Some(JsonRpcError {
                    code: -32601,
                    message: format!("method not found: {other}"),
                }),
            },
        };

        write_response(&resp)?;
    }

    Ok(())
}
