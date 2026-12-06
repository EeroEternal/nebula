//! Pluggable persistence layer for the deterministic `LocalMetaStore` engine.
//!
//! - `NullStorage`: pure in-memory (single-node dev/test or ephemeral shard).
//! - `WalStorage`: append-only CRC32-framed WAL + atomic snapshot compaction
//!   with zero native/C++ dependencies.

use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result};

use crate::command::{MetaCommand, MetaSnapshot};

/// Persistence backend for `LocalMetaStore`.
///
/// This trait is intentionally synchronous & narrow so it can be wrapped by
/// single-node WAL storage today or a replicated consensus log (e.g. OpenRaft)
/// tomorrow without changing the state machine.
pub trait LogStorage: Send + Sync {
    fn load(&self) -> Result<(Option<MetaSnapshot>, Vec<MetaCommand>)>;
    fn append(&self, cmd: &MetaCommand) -> Result<()>;
    fn save_snapshot(&self, snapshot: &MetaSnapshot) -> Result<()>;
    fn wal_entries_since_snapshot(&self) -> usize {
        0
    }
}

/// Pure in-memory storage backend (no disk I/O).
#[derive(Debug, Default)]
pub struct NullStorage;

impl LogStorage for NullStorage {
    fn load(&self) -> Result<(Option<MetaSnapshot>, Vec<MetaCommand>)> {
        Ok((None, Vec::new()))
    }

    fn append(&self, _cmd: &MetaCommand) -> Result<()> {
        Ok(())
    }

    fn save_snapshot(&self, _snapshot: &MetaSnapshot) -> Result<()> {
        Ok(())
    }
}

/// Simple, self-contained CRC32-framed WAL + atomic JSON snapshot storage.
///
/// Frame layout: `[len: u32 LE][crc32: u32 LE][payload: len bytes (JSON)]`.
/// Truncated tail frames from an unclean shutdown are safely ignored on load.
pub struct WalStorage {
    dir: PathBuf,
    state: Mutex<WalState>,
    fsync_on_write: bool,
}

struct WalState {
    file: File,
    entries_since_snapshot: usize,
}

impl WalStorage {
    pub fn open(dir: impl AsRef<Path>, fsync_on_write: bool) -> Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        fs::create_dir_all(&dir)
            .with_context(|| format!("failed to create meta storage dir {}", dir.display()))?;
        let wal_path = dir.join("wal.log");
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&wal_path)
            .with_context(|| format!("failed to open WAL file {}", wal_path.display()))?;
        Ok(Self {
            dir,
            state: Mutex::new(WalState {
                file,
                entries_since_snapshot: 0,
            }),
            fsync_on_write,
        })
    }

    fn snapshot_path(&self) -> PathBuf {
        self.dir.join("snapshot.json")
    }

    fn wal_path(&self) -> PathBuf {
        self.dir.join("wal.log")
    }
}

impl LogStorage for WalStorage {
    fn load(&self) -> Result<(Option<MetaSnapshot>, Vec<MetaCommand>)> {
        let snapshot = if self.snapshot_path().exists() {
            let bytes = fs::read(self.snapshot_path())
                .with_context(|| format!("failed to read {}", self.snapshot_path().display()))?;
            let snap: MetaSnapshot = serde_json::from_slice(&bytes)
                .with_context(|| format!("corrupt snapshot {}", self.snapshot_path().display()))?;
            Some(snap)
        } else {
            None
        };

        let mut commands = Vec::new();
        let wal_path = self.wal_path();
        if wal_path.exists() {
            let f = File::open(&wal_path)?;
            let mut reader = BufReader::new(f);
            let mut header = [0u8; 8];
            loop {
                match reader.read_exact(&mut header) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                    Err(e) => return Err(e.into()),
                }
                let len = u32::from_le_bytes(header[0..4].try_into().unwrap()) as usize;
                let expected_crc = u32::from_le_bytes(header[4..8].try_into().unwrap());
                let mut payload = vec![0u8; len];
                match reader.read_exact(&mut payload) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                        tracing::warn!(
                            path = %wal_path.display(),
                            "ignoring truncated trailing WAL frame"
                        );
                        break;
                    }
                    Err(e) => return Err(e.into()),
                }
                let actual_crc = crc32_ieee(&payload);
                if actual_crc != expected_crc {
                    tracing::warn!(
                        path = %wal_path.display(),
                        expected_crc,
                        actual_crc,
                        "stopping WAL replay at checksum mismatch"
                    );
                    break;
                }
                let cmd: MetaCommand = serde_json::from_slice(&payload)?;
                commands.push(cmd);
            }
        }

        if let Ok(mut st) = self.state.lock() {
            st.entries_since_snapshot = commands.len();
        }
        Ok((snapshot, commands))
    }

    fn append(&self, cmd: &MetaCommand) -> Result<()> {
        let payload = serde_json::to_vec(cmd)?;
        let len: u32 = payload
            .len()
            .try_into()
            .context("WAL command payload exceeds u32::MAX")?;
        let crc = crc32_ieee(&payload);

        let mut buf = Vec::with_capacity(8 + payload.len());
        buf.extend_from_slice(&len.to_le_bytes());
        buf.extend_from_slice(&crc.to_le_bytes());
        buf.extend_from_slice(&payload);

        let mut st = self.state.lock().expect("wal mutex poisoned");
        st.file.write_all(&buf)?;
        if self.fsync_on_write {
            st.file.sync_data()?;
        }
        st.entries_since_snapshot += 1;
        Ok(())
    }

    fn save_snapshot(&self, snapshot: &MetaSnapshot) -> Result<()> {
        let bytes = serde_json::to_vec(snapshot)?;
        let tmp_path = self.dir.join("snapshot.json.tmp");
        let snap_path = self.snapshot_path();
        {
            let mut tmp = File::create(&tmp_path)?;
            tmp.write_all(&bytes)?;
            tmp.sync_all()?;
        }
        fs::rename(&tmp_path, &snap_path)?;

        // Reset WAL after durable snapshot commit.
        let mut st = self.state.lock().expect("wal mutex poisoned");
        let wal_path = self.wal_path();
        let new_file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&wal_path)?;
        new_file.sync_all()?;
        st.file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&wal_path)?;
        st.entries_since_snapshot = 0;
        Ok(())
    }

    fn wal_entries_since_snapshot(&self) -> usize {
        self.state
            .lock()
            .map(|st| st.entries_since_snapshot)
            .unwrap_or(0)
    }
}

/// Standard IEEE 802.3 CRC-32 (polynomial 0xEDB88320), zero external dependencies.
pub(crate) fn crc32_ieee(bytes: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in bytes {
        crc ^= b as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_known_vector() {
        assert_eq!(crc32_ieee(b"123456789"), 0xCBF4_3926);
    }
}
