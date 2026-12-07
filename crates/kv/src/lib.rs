//! Nebula native Rust KV Cache Management module (`crates/kv`).
//!
//! Replaces external LMCache components with a unified Rust crate providing:
//! - [`store::TieredKvStore`]: L1 Host DRAM + L2 Local NVMe/Disk tensor storage
//!   with LRU eviction, pin leases, and per-tenant byte quotas.
//! - [`manager::NebulaKvManager`]: unified prefix lookup, pin/unpin/clear
//!   lifecycle control, and Prometheus telemetry across vLLM, SGLang, and zstep.
//! - [`kv_hash`] & [`kv_events`]: engine-agnostic `sha256_cbor` prefix block
//!   hashing and ZMQ KV-event indexing (`PrefixIndex`).
//! - [`server`] & [`client`]: Axum HTTP/binary KV server (`nebula serve kv`)
//!   and async Rust client (`NebulaKvClient`).

pub mod client;
pub mod kv_events;
pub mod kv_hash;
pub mod manager;
pub mod server;
pub mod store;

pub use client::NebulaKvClient;
pub use kv_events::{encode_stored_batch, kv_events_loop, KvEvent, PrefixIndex};
pub use kv_hash::{compute_block_hashes, external as external_block_hash, DEFAULT_BLOCK_SIZE};
pub use manager::{
    chunk_hash_hex, token_chunk_hashes, LifecycleResponse, LookupResponse, NebulaKvManager,
};
pub use server::{build_router, serve};
pub use store::{
    KvChunkKey, KvChunkMeta, KvStoreConfig, KvStoreError, KvStoreStats, KvTier, TieredKvStore,
    DEFAULT_CHUNK_TOKENS,
};
