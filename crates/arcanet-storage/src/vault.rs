use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard},
    time::UNIX_EPOCH,
};

use serde::{Deserialize, Serialize};

use crate::{Result, StorageError};

/// Default vault quota: 5 GiB.
pub const DEFAULT_QUOTA_BYTES: u64 = 5 * 1024 * 1024 * 1024;

const META_FILE: &str = ".meta.json";

/// Read-only vault totals. Never deletes temporary files or rewrites metadata.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VaultInspect {
    pub chunk_count: usize,
    pub usage_bytes: u64,
}

/// Inspect a vault directory without mutating it. Suitable for status/diagnostic
/// endpoints that may run concurrently with a live node writing chunks.
pub fn inspect_vault_readonly(root: &Path) -> Result<VaultInspect> {
    let mut stats = VaultInspect::default();
    if !root.is_dir() {
        return Ok(stats);
    }
    for bucket in fs::read_dir(root)? {
        let bucket = bucket?;
        if !bucket.file_type()?.is_dir() {
            continue;
        }
        let bucket_name = bucket.file_name();
        let Some(bucket_name) = bucket_name.to_str() else {
            continue;
        };
        if bucket_name.len() != 2
            || !bucket_name
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            continue;
        }
        for file in fs::read_dir(bucket.path())? {
            let file = file?;
            if !file.file_type()?.is_file() {
                continue;
            }
            let name = file.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if name.ends_with(".tmp") || validate_chunk_id(name).is_err() {
                continue;
            }
            stats.chunk_count += 1;
            stats.usage_bytes += file.metadata()?.len();
        }
    }
    Ok(stats)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Entry {
    size: u64,
    last_used: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct MetaFile {
    clock: u64,
    entries: HashMap<String, Entry>,
}

struct State {
    clock: u64,
    entries: HashMap<String, Entry>,
    usage: u64,
}

/// Content-addressed local chunk vault with quota enforcement and LRU eviction.
pub struct Vault {
    root: PathBuf,
    quota_bytes: u64,
    state: Mutex<State>,
}

fn validate_chunk_id(chunk_id: &str) -> Result<()> {
    if chunk_id.len() == 64
        && chunk_id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        Ok(())
    } else {
        Err(StorageError::InvalidChunkId(chunk_id.to_string()))
    }
}

impl Vault {
    /// Opens (or creates) a vault at `root` with the given quota in bytes.
    pub fn open(root: impl AsRef<Path>, quota_bytes: u64) -> Result<Self> {
        let root = root.as_ref().to_path_buf();
        fs::create_dir_all(&root)?;

        // Clean up leftover root-level temp file from interrupted metadata writes.
        let root_tmp = root.join(format!("{META_FILE}.tmp"));
        if root_tmp.exists() {
            let _ = fs::remove_file(root_tmp);
        }

        let meta_path = root.join(META_FILE);
        let meta: MetaFile = fs::read_to_string(&meta_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();

        let mut entries = HashMap::new();
        let mut usage = 0u64;
        let mut max_last_used = 0u64;

        for bucket in fs::read_dir(&root)? {
            let bucket = bucket?;
            if !bucket.file_type()?.is_dir() {
                continue;
            }
            let bucket_name = bucket.file_name();
            let Some(bucket_name) = bucket_name.to_str() else {
                continue;
            };
            if bucket_name.len() != 2
                || !bucket_name
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                continue;
            }
            for file in fs::read_dir(bucket.path())? {
                let file = file?;
                let path = file.path();
                if !file.file_type()?.is_file() {
                    continue;
                }
                let name = file.file_name();
                let Some(name) = name.to_str() else {
                    continue;
                };
                if name.ends_with(".tmp") {
                    let _ = fs::remove_file(&path);
                    continue;
                }
                if validate_chunk_id(name).is_err() {
                    continue;
                }
                let size = file.metadata()?.len();
                let entry = match meta.entries.get(name) {
                    Some(e) if e.size == size => e.clone(),
                    _ => {
                        let last_used = file
                            .metadata()
                            .ok()
                            .and_then(|m| m.modified().ok())
                            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                            .map(|d| d.as_secs())
                            .unwrap_or(0);
                        Entry { size, last_used }
                    }
                };
                max_last_used = max_last_used.max(entry.last_used);
                usage += size;
                entries.insert(name.to_string(), entry);
            }
        }

        let clock = meta.clock.max(max_last_used).saturating_add(1);
        let state = State {
            clock,
            entries,
            usage,
        };
        let vault = Vault {
            root,
            quota_bytes,
            state: Mutex::new(state),
        };
        {
            let guard = vault.lock()?;
            vault.write_meta(&guard)?;
        }
        Ok(vault)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn quota_bytes(&self) -> u64 {
        self.quota_bytes
    }

    fn lock(&self) -> Result<MutexGuard<'_, State>> {
        self.state.lock().map_err(|_| StorageError::LockPoisoned)
    }

    fn chunk_path(&self, chunk_id: &str) -> PathBuf {
        self.root.join(&chunk_id[..2]).join(chunk_id)
    }

    fn write_meta(&self, state: &State) -> Result<()> {
        let meta = MetaFile {
            clock: state.clock,
            entries: state.entries.clone(),
        };
        let json = serde_json::to_vec(&meta)?;
        let tmp = self.root.join(format!("{META_FILE}.tmp"));
        let dest = self.root.join(META_FILE);
        fs::write(&tmp, json)?;
        if dest.exists() {
            let _ = fs::remove_file(&dest);
        }
        fs::rename(&tmp, &dest)?;
        Ok(())
    }

    /// Stores a chunk after verifying that its BLAKE3 digest matches `chunk_id`.
    ///
    /// Evicts least-recently-used chunks when the quota would be exceeded.
    pub fn put_chunk(&self, chunk_id: &str, data: &[u8]) -> Result<()> {
        self.put_chunk_inner(chunk_id, data, true)
    }

    /// Stores a chunk without rewriting `.meta.json` for every chunk. Call
    /// [`Self::flush_meta`] after a batch; if the process stops before that,
    /// the next [`Self::open`] rebuilds entries by scanning the bucket files.
    pub fn put_chunk_deferred(&self, chunk_id: &str, data: &[u8]) -> Result<()> {
        self.put_chunk_inner(chunk_id, data, false)
    }

    /// Persists accumulated LRU/entry metadata after deferred writes.
    pub fn flush_meta(&self) -> Result<()> {
        let state = self.lock()?;
        self.write_meta(&state)
    }

    fn put_chunk_inner(&self, chunk_id: &str, data: &[u8], persist_meta: bool) -> Result<()> {
        validate_chunk_id(chunk_id)?;
        let actual = blake3::hash(data).to_hex().to_string();
        if actual != chunk_id {
            return Err(StorageError::HashMismatch(chunk_id.to_string()));
        }
        let size = data.len() as u64;
        if size > self.quota_bytes {
            return Err(StorageError::ExceedsQuota {
                chunk_id: chunk_id.to_string(),
                size,
                quota: self.quota_bytes,
            });
        }

        let mut state = self.lock()?;

        // Re-writing the same chunk is idempotent: just refresh its LRU stamp.
        let same_existing = state.entries.get(chunk_id).is_some_and(|e| e.size == size);
        if same_existing && self.chunk_path(chunk_id).exists() {
            state.clock += 1;
            let clock = state.clock;
            if let Some(entry) = state.entries.get_mut(chunk_id) {
                entry.last_used = clock;
            }
            if persist_meta {
                self.write_meta(&state)?;
            }
            return Ok(());
        }

        // Remove any stale entry for this id before computing free space.
        if let Some(old) = state.entries.remove(chunk_id) {
            state.usage -= old.size;
        }

        // LRU eviction until the new chunk fits.
        while state.usage + size > self.quota_bytes {
            let victim = state
                .entries
                .iter()
                .min_by_key(|(_, e)| e.last_used)
                .map(|(id, _)| id.clone());
            let Some(victim) = victim else {
                return Err(StorageError::ExceedsQuota {
                    chunk_id: chunk_id.to_string(),
                    size,
                    quota: self.quota_bytes,
                });
            };
            if let Some(entry) = state.entries.remove(&victim) {
                state.usage -= entry.size;
                let path = self.chunk_path(&victim);
                if path.exists() {
                    let _ = fs::remove_file(path);
                }
            }
        }

        let bucket = self.root.join(&chunk_id[..2]);
        fs::create_dir_all(&bucket)?;
        let tmp = bucket.join(format!(".{chunk_id}.tmp"));
        let dest = bucket.join(chunk_id);
        fs::write(&tmp, data)?;
        if dest.exists() {
            fs::remove_file(&dest)?;
        }
        fs::rename(&tmp, &dest)?;

        state.clock += 1;
        let clock = state.clock;
        state.entries.insert(
            chunk_id.to_string(),
            Entry {
                size,
                last_used: clock,
            },
        );
        state.usage += size;
        if persist_meta {
            self.write_meta(&state)?;
        }
        Ok(())
    }

    /// Returns the chunk if present, refreshing its LRU timestamp.
    ///
    /// A corrupted file on disk is removed and reported as [`StorageError::HashMismatch`].
    pub fn get_chunk(&self, chunk_id: &str) -> Result<Option<Vec<u8>>> {
        validate_chunk_id(chunk_id)?;
        let mut state = self.lock()?;
        if !state.entries.contains_key(chunk_id) {
            return Ok(None);
        }
        let path = self.chunk_path(chunk_id);
        let data = match fs::read(&path) {
            Ok(data) => data,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if let Some(old) = state.entries.remove(chunk_id) {
                    state.usage -= old.size;
                }
                self.write_meta(&state)?;
                return Ok(None);
            }
            Err(e) => return Err(e.into()),
        };

        if blake3::hash(&data).to_hex().to_string() != chunk_id {
            let _ = fs::remove_file(&path);
            if let Some(old) = state.entries.remove(chunk_id) {
                state.usage -= old.size;
            }
            self.write_meta(&state)?;
            return Err(StorageError::HashMismatch(chunk_id.to_string()));
        }

        state.clock += 1;
        let clock = state.clock;
        if let Some(entry) = state.entries.get_mut(chunk_id) {
            entry.last_used = clock;
        }
        self.write_meta(&state)?;
        Ok(Some(data))
    }

    pub fn contains(&self, chunk_id: &str) -> Result<bool> {
        validate_chunk_id(chunk_id)?;
        Ok(self.lock()?.entries.contains_key(chunk_id))
    }

    pub fn remove_chunk(&self, chunk_id: &str) -> Result<bool> {
        validate_chunk_id(chunk_id)?;
        let mut state = self.lock()?;
        let removed = state.entries.remove(chunk_id).is_some();
        if removed {
            let path = self.chunk_path(chunk_id);
            if path.exists() {
                let _ = fs::remove_file(path);
            }
            // Recompute usage conservatively from remaining entries.
            state.usage = state.entries.values().map(|e| e.size).sum();
            self.write_meta(&state)?;
        }
        Ok(removed)
    }

    pub fn usage_bytes(&self) -> Result<u64> {
        Ok(self.lock()?.usage)
    }

    pub fn chunk_count(&self) -> Result<usize> {
        Ok(self.lock()?.entries.len())
    }

    pub fn list_chunk_ids(&self) -> Result<Vec<String>> {
        let state = self.lock()?;
        let mut ids: Vec<String> = state.entries.keys().cloned().collect();
        ids.sort();
        Ok(ids)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn chunk(bytes: &[u8]) -> (String, Vec<u8>) {
        (blake3::hash(bytes).to_hex().to_string(), bytes.to_vec())
    }

    #[test]
    fn put_get_contains_remove() {
        let dir = tempfile::tempdir().unwrap();
        let vault = Vault::open(dir.path(), 1024).unwrap();
        let (id, data) = chunk(b"hello world");

        assert!(!vault.contains(&id).unwrap());
        vault.put_chunk(&id, &data).unwrap();
        assert!(vault.contains(&id).unwrap());
        assert_eq!(vault.get_chunk(&id).unwrap(), Some(data.clone()));
        assert_eq!(vault.usage_bytes().unwrap(), data.len() as u64);
        assert_eq!(vault.chunk_count().unwrap(), 1);

        // Bucketed path layout: <root>/<id[..2]>/<id>
        let path = dir.path().join(&id[..2]).join(&id);
        assert!(path.is_file());

        assert!(vault.remove_chunk(&id).unwrap());
        assert!(!vault.contains(&id).unwrap());
        assert_eq!(vault.usage_bytes().unwrap(), 0);
    }

    #[test]
    fn rejects_bad_hash_bad_id_and_oversized_chunk() {
        let dir = tempfile::tempdir().unwrap();
        let vault = Vault::open(dir.path(), 16).unwrap();

        let (id, mut data) = chunk(b"12345678");
        data[0] ^= 0xFF;
        assert!(matches!(
            vault.put_chunk(&id, &data).unwrap_err(),
            StorageError::HashMismatch(_)
        ));

        assert!(matches!(
            vault.put_chunk("../escape", b"x").unwrap_err(),
            StorageError::InvalidChunkId(_)
        ));

        let (big_id, big_data) = chunk(b"0123456789abcdefX"); // 17 bytes > quota 16
        assert!(matches!(
            vault.put_chunk(&big_id, &big_data).unwrap_err(),
            StorageError::ExceedsQuota { .. }
        ));
    }

    #[test]
    fn lru_eviction_respects_access_order() {
        let dir = tempfile::tempdir().unwrap();
        // quota fits exactly two 10-byte chunks
        let vault = Vault::open(dir.path(), 20).unwrap();
        let (a_id, a) = chunk(b"aaaaaaaaaa");
        let (b_id, b) = chunk(b"bbbbbbbbbb");
        let (c_id, c) = chunk(b"cccccccccc");

        vault.put_chunk(&a_id, &a).unwrap();
        vault.put_chunk(&b_id, &b).unwrap();
        // Touch A so B becomes least recently used.
        assert!(vault.get_chunk(&a_id).unwrap().is_some());
        vault.put_chunk(&c_id, &c).unwrap();

        assert!(vault.contains(&a_id).unwrap());
        assert!(!vault.contains(&b_id).unwrap());
        assert!(vault.contains(&c_id).unwrap());
        assert_eq!(vault.usage_bytes().unwrap(), 20);
        assert_eq!(vault.chunk_count().unwrap(), 2);
        assert!(!dir.path().join(&b_id[..2]).join(&b_id).exists());
    }

    #[test]
    fn duplicate_put_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let vault = Vault::open(dir.path(), 100).unwrap();
        let (id, data) = chunk(b"same chunk");
        vault.put_chunk(&id, &data).unwrap();
        vault.put_chunk(&id, &data).unwrap();
        assert_eq!(vault.usage_bytes().unwrap(), data.len() as u64);
        assert_eq!(vault.chunk_count().unwrap(), 1);
    }

    #[test]
    fn reopen_recovers_state_and_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let (a_id, a) = chunk(b"persisted chunk");
        {
            let vault = Vault::open(dir.path(), 1024).unwrap();
            vault.put_chunk(&a_id, &a).unwrap();
        }
        let vault = Vault::open(dir.path(), 1024).unwrap();
        assert!(vault.contains(&a_id).unwrap());
        assert_eq!(vault.get_chunk(&a_id).unwrap(), Some(a));
        assert_eq!(vault.chunk_count().unwrap(), 1);
    }

    #[test]
    fn corrupted_disk_file_is_reported_and_removed() {
        let dir = tempfile::tempdir().unwrap();
        let vault = Vault::open(dir.path(), 1024).unwrap();
        let (id, data) = chunk(b"good chunk");
        vault.put_chunk(&id, &data).unwrap();
        fs::write(dir.path().join(&id[..2]).join(&id), b"tampered").unwrap();
        assert!(matches!(
            vault.get_chunk(&id).unwrap_err(),
            StorageError::HashMismatch(_)
        ));
        assert!(!vault.contains(&id).unwrap());
    }

    #[test]
    fn inspect_readonly_does_not_delete_tmp_or_write_meta() {
        let dir = tempfile::tempdir().unwrap();
        let (id, data) = chunk(b"readonly inspect");
        let bucket = dir.path().join(&id[..2]);
        fs::create_dir_all(&bucket).unwrap();
        fs::write(bucket.join(&id), &data).unwrap();
        fs::write(bucket.join(format!(".{id}.tmp")), b"in progress").unwrap();
        assert!(!dir.path().join(META_FILE).exists());

        let stats = inspect_vault_readonly(dir.path()).unwrap();
        assert_eq!(stats.chunk_count, 1);
        assert_eq!(stats.usage_bytes, data.len() as u64);
        assert!(bucket.join(format!(".{id}.tmp")).exists());
        assert!(!dir.path().join(META_FILE).exists());
    }

    #[test]
    fn concurrent_put_get() {
        let dir = tempfile::tempdir().unwrap();
        let vault = Arc::new(Vault::open(dir.path(), 1024 * 1024).unwrap());
        let mut handles = Vec::new();
        for t in 0..4u8 {
            let vault = Arc::clone(&vault);
            handles.push(std::thread::spawn(move || {
                let payload = vec![t; 1024];
                let id = blake3::hash(&payload).to_hex().to_string();
                vault.put_chunk(&id, &payload).unwrap();
                assert_eq!(vault.get_chunk(&id).unwrap(), Some(payload));
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(vault.chunk_count().unwrap(), 4);
    }
}
