//! Wire protocol types shared between `MetaServer` (`nebula-metad`) and `RemoteMetaStore`.

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use serde::{Deserialize, Serialize};

pub fn encode_bytes(bytes: &[u8]) -> String {
    B64.encode(bytes)
}

pub fn decode_bytes(s: &str) -> anyhow::Result<Vec<u8>> {
    Ok(B64.decode(s)?)
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PutRequest {
    pub key: String,
    pub value_b64: String,
    #[serde(default)]
    pub ttl_ms: Option<u64>,
    #[serde(default)]
    pub lease_id: Option<i64>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RevisionResponse {
    pub revision: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct GetRequest {
    pub key: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct GetResponse {
    pub found: bool,
    #[serde(default)]
    pub value_b64: Option<String>,
    #[serde(default)]
    pub revision: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct DeleteRequest {
    pub key: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ListPrefixRequest {
    pub prefix: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct KvItem {
    pub key: String,
    pub value_b64: String,
    pub revision: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ListPrefixResponse {
    pub items: Vec<KvItem>,
    pub snapshot_revision: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CasRequest {
    pub key: String,
    pub expected_revision: u64,
    pub value_b64: String,
    #[serde(default)]
    pub guards: Vec<(String, u64)>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CasResponse {
    pub succeeded: bool,
    pub revision: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct GrantLeaseRequest {
    pub ttl_secs: i64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct GrantLeaseResponse {
    pub lease_id: i64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct LeaseIdRequest {
    pub lease_id: i64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct WatchQuery {
    pub prefix: String,
    #[serde(default)]
    pub start_revision_exclusive: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct WireWatchEvent {
    pub key: String,
    #[serde(default)]
    pub value_b64: Option<String>,
    pub revision: u64,
}
