//! Deterministic command & snapshot model for the MetaStore state machine.
//!
//! Every mutating operation carries explicit timestamps (`now_ms` / `expires_at_ms`)
//! so that replaying a WAL or replicating commands via Raft (e.g. OpenRaft) yields
//! bit-for-bit identical state transitions across nodes.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StoredEntry {
    pub value: Vec<u8>,
    pub mod_revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_id: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LeaseRecord {
    pub ttl_ms: u64,
    pub expires_at_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum MetaCommand {
    Put {
        key: String,
        value: Vec<u8>,
        expires_at_ms: Option<u64>,
        lease_id: Option<i64>,
    },
    Delete {
        key: String,
    },
    CasGuarded {
        key: String,
        expected_revision: u64,
        value: Vec<u8>,
        guards: Vec<(String, u64)>,
    },
    GrantLease {
        lease_id: i64,
        ttl_ms: u64,
        expires_at_ms: u64,
    },
    KeepAliveLease {
        lease_id: i64,
        expires_at_ms: u64,
    },
    RevokeLease {
        lease_id: i64,
    },
    ExpireAt {
        now_ms: u64,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum MetaResponse {
    Revision(u64),
    Cas { succeeded: bool, revision: u64 },
    LeaseGranted(i64),
    LeaseRenewed(bool),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MetaSnapshot {
    pub revision: u64,
    pub next_lease_id: i64,
    pub kv: BTreeMap<String, StoredEntry>,
    pub leases: BTreeMap<i64, LeaseRecord>,
}
