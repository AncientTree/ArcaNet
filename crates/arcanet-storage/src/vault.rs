use std::{
    collections::HashMap,
    fs::{self, OpenOptions},
    io::{BufReader, Read, Write},
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard},
    time::UNIX_EPOCH,
};

use serde::{Deserialize, Serialize};

use crate::{Result, StorageError};

/// Default vault quota: 5 GiB.
pub const DEFAULT_QUOTA_BYTES: u64 = 5 * 1024 * 1024 * 1024;

const META_FILE: &str = ".meta.json";
const STATS_FILE: &str = ".stats.json";
const INDEX_FILE: &str = ".index";
const RECORD_SIZE: usize = 32 + 8 + 8 + 1;

/// Read-only vault totals. Never deletes temporary files or rewrites metadata.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VaultInspect {
    pub chunk_count: usize,
    pub usage_bytes: u64,
}

/// Inspect a vault directory without mutating it. Suitable for status/diagnostic
/// endpoints that may run concurrently with a live node writing chunks.
pub fn inspect_vault_readonly(root: &Path) -> Result<VaultInspect> {
    if let Ok(text) = fs::read_to_string(root.join(STATS_FILE)) {
        if let Ok(stats) = serde_json::from_str::<StatsFile>(&text) {
            return Ok(VaultInspect {
                chunk_count: stats.chunk_count,
                usage_bytes: stats.usage_bytes,
            });
        }
    }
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

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct StatsFile {
    #[serde(default)]
    clock: u64,
    #[serde(default)]
    chunk_count: usize,
    #[serde(default)]
    usage_bytes: u64,
}

struct State {
    clock: u64,
    usage: u64,
    count: usize,
    /// Per-bucket oldest last_used timestamp, built lazily on first eviction.
    bucket_hints: Option<HashMap<u8, u64>>,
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

fn hex_encode(bytes: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn hex_decode(chunk_id: &str) -> Option<[u8; 32]> {
    if chunk_id.len() != 64 {
        return None;
    }
    let bytes = chunk_id.as_bytes();
    let mut out = [0u8; 32];
    for i in 0..32 {
        let hi = (bytes[i * 2] as char).to_digit(16)?;
        let lo = (bytes[i * 2 + 1] as char).to_digit(16)?;
        out[i] = ((hi << 4) | lo) as u8;
    }
    Some(out)
}

fn bucket_of(chunk_id: &str) -> u8 {
    u8::from_str_radix(&chunk_id[..2], 16).unwrap_or(0)
}

fn scan_bucket_dir(dir: &Path) -> Result<HashMap<[u8; 32], (u64, u64)>> {
    let mut map = HashMap::new();
    if !dir.is_dir() {
        return Ok(map);
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if validate_chunk_id(name).is_err() {
            continue;
        }
        let meta = match entry.metadata() {
            Ok(meta) if meta.is_file() => meta,
            _ => continue,
        };
        let Some(id) = hex_decode(name) else {
            continue;
        };
        let last_used = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        map.insert(id, (meta.len(), last_used));
    }
    Ok(map)
}

fn write_bucket_index(root: &Path, bucket: u8, map: &HashMap<[u8; 32], (u64, u64)>) -> Result<()> {
    let dir = root.join(format!("{bucket:02x}"));
    fs::create_dir_all(&dir)?;
    let tmp = dir.join(".index.tmp");
    let mut buf = Vec::with_capacity(map.len().saturating_mul(RECORD_SIZE));
    for (id, (size, last_used)) in map {
        buf.extend_from_slice(id);
        buf.extend_from_slice(&last_used.to_le_bytes());
        buf.extend_from_slice(&size.to_le_bytes());
        buf.push(1);
    }
    fs::write(&tmp, &buf)?;
    let dest = dir.join(INDEX_FILE);
    if dest.exists() {
        let _ = fs::remove_file(&dest);
    }
    fs::rename(&tmp, &dest)?;
    Ok(())
}

fn load_bucket_index(root: &Path, bucket: u8) -> Result<HashMap<[u8; 32], (u64, u64)>> {
    let dir = root.join(format!("{bucket:02x}"));
    let index_path = dir.join(INDEX_FILE);
    if let Ok(data) = fs::read(&index_path) {
        let mut map = HashMap::new();
        let (records, _) = data.as_chunks::<RECORD_SIZE>();
        for record in records {
            let mut id = [0u8; 32];
            id.copy_from_slice(&record[..32]);
            let last_used = u64::from_le_bytes(record[32..40].try_into().unwrap());
            let size = u64::from_le_bytes(record[40..48].try_into().unwrap());
            let live = record[48] != 0;
            if live && (size > 0 || last_used > 0) {
                map.insert(id, (size, last_used));
            } else {
                map.remove(&id);
            }
        }
        return Ok(map);
    }
    let map = scan_bucket_dir(&dir)?;
    if !map.is_empty() {
        let _ = write_bucket_index(root, bucket, &map);
    }
    Ok(map)
}

fn append_index_record(
    root: &Path,
    bucket: u8,
    id: &[u8; 32],
    last_used: u64,
    size: u64,
    live: bool,
) -> Result<()> {
    let dir = root.join(format!("{bucket:02x}"));
    fs::create_dir_all(&dir)?;
    let path = dir.join(INDEX_FILE);
    let mut record = [0u8; RECORD_SIZE];
    record[..32].copy_from_slice(id);
    record[32..40].copy_from_slice(&last_used.to_le_bytes());
    record[40..48].copy_from_slice(&size.to_le_bytes());
    record[48] = if live { 1 } else { 0 };
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(&record)?;
    Ok(())
}

fn ensure_index_before_append(root: &Path, bucket: u8) -> Result<()> {
    let dir = root.join(format!("{bucket:02x}"));
    if dir.join(INDEX_FILE).exists() {
        return Ok(());
    }
    if !dir.is_dir() {
        return Ok(());
    }
    let map = scan_bucket_dir(&dir)?;
    if !map.is_empty() {
        write_bucket_index(root, bucket, &map)?;
    }
    Ok(())
}

/// Scan legacy `.meta.json` without loading the whole map into memory.
fn scan_legacy_meta(root: &Path) -> Option<StatsFile> {
    let file = fs::File::open(root.join(META_FILE)).ok()?;
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    const SIZE: &[u8] = b"\"size\":";
    const LAST: &[u8] = b"\"last_used\":";
    #[derive(Clone, Copy)]
    enum Field {
        Size,
        Last,
    }
    #[derive(Clone, Copy)]
    enum State {
        Search(usize, usize),
        SkipWs(Field),
        Digits(Field, u64),
    }
    let mut state = State::Search(0, 0);
    let mut count = 0usize;
    let mut usage = 0u64;
    let mut max_last = 0u64;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        for &b in &buf[..n] {
            state = match state {
                State::Search(mut ms, mut ml) => {
                    if b == b'"' {
                        if ms == 0 || (ms < SIZE.len() && b != SIZE[ms]) {
                            ms = 1;
                        } else if ms < SIZE.len() {
                            ms += 1;
                        }
                        if ml == 0 || (ml < LAST.len() && b != LAST[ml]) {
                            ml = 1;
                        } else if ml < LAST.len() {
                            ml += 1;
                        }
                    } else {
                        if ms > 0 {
                            ms = if ms < SIZE.len() && b == SIZE[ms] {
                                ms + 1
                            } else {
                                0
                            };
                        }
                        if ml > 0 {
                            ml = if ml < LAST.len() && b == LAST[ml] {
                                ml + 1
                            } else {
                                0
                            };
                        }
                    }
                    if ms == SIZE.len() {
                        State::SkipWs(Field::Size)
                    } else if ml == LAST.len() {
                        State::SkipWs(Field::Last)
                    } else {
                        State::Search(ms, ml)
                    }
                }
                State::SkipWs(field) => {
                    if b.is_ascii_whitespace() {
                        State::SkipWs(field)
                    } else if b.is_ascii_digit() {
                        State::Digits(field, (b - b'0') as u64)
                    } else if b == b'"' {
                        State::Search(1, 1)
                    } else {
                        State::Search(0, 0)
                    }
                }
                State::Digits(field, value) => {
                    if b.is_ascii_digit() {
                        State::Digits(
                            field,
                            value
                                .saturating_mul(10)
                                .saturating_add((b - b'0') as u64),
                        )
                    } else {
                        match field {
                            Field::Size => {
                                count += 1;
                                usage = usage.saturating_add(value);
                            }
                            Field::Last => max_last = max_last.max(value),
                        }
                        if b == b'"' {
                            State::Search(1, 1)
                        } else {
                            State::Search(0, 0)
                        }
                    }
                }
            };
        }
    }
    if let State::Digits(field, value) = state {
        match field {
            Field::Size => {
                count += 1;
                usage = usage.saturating_add(value);
            }
            Field::Last => max_last = max_last.max(value),
        }
    }
    Some(StatsFile {
        clock: max_last,
        chunk_count: count,
        usage_bytes: usage,
    })
}

fn inspect_vault_readonly_no_stats(root: &Path) -> Result<VaultInspect> {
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

fn scan_stats_from_dirs(root: &Path) -> Result<StatsFile> {
    let inspect = inspect_vault_readonly_no_stats(root)?;
    Ok(StatsFile {
        clock: 0,
        chunk_count: inspect.chunk_count,
        usage_bytes: inspect.usage_bytes,
    })
}

/// Content-addressed local chunk vault with quota enforcement and LRU eviction.
pub struct Vault {
    root: PathBuf,
    quota_bytes: u64,
    state: Mutex<State>,
}

impl Vault {
    /// Opens (or creates) a vault at `root` with the given quota in bytes.
    ///
    /// Opening is O(1): it reads only a small stats header instead of loading
    /// every chunk entry into memory. Legacy `.meta.json` files are summarized
    /// once and replaced by `.stats.json`.
    pub fn open(root: impl AsRef<Path>, quota_bytes: u64) -> Result<Self> {
        let root = root.as_ref().to_path_buf();
        fs::create_dir_all(&root)?;

        let root_tmp = root.join(format!("{STATS_FILE}.tmp"));
        if root_tmp.exists() {
            let _ = fs::remove_file(&root_tmp);
        }

        let stats_path = root.join(STATS_FILE);
        let mut migrated_legacy = false;
        let stats = if let Ok(text) = fs::read_to_string(&stats_path) {
            serde_json::from_str::<StatsFile>(&text).unwrap_or_else(|_| {
                migrated_legacy = true;
                scan_legacy_meta(&root)
                    .or_else(|| scan_stats_from_dirs(&root).ok())
                    .unwrap_or_default()
            })
        } else if root.join(META_FILE).exists() {
            migrated_legacy = true;
            scan_legacy_meta(&root)
                .or_else(|| scan_stats_from_dirs(&root).ok())
                .unwrap_or_default()
        } else if root
            .read_dir()
            .ok()
            .map(|mut rd| rd.any(|e| e.ok().is_some_and(|e| e.path().is_dir())))
            .unwrap_or(false)
        {
            scan_stats_from_dirs(&root).unwrap_or_default()
        } else {
            StatsFile::default()
        };
        let state = State {
            clock: stats.clock,
            usage: stats.usage_bytes,
            count: stats.chunk_count,
            bucket_hints: None,
        };
        let vault = Vault {
            root,
            quota_bytes,
            state: Mutex::new(state),
        };
        if migrated_legacy || !stats_path.exists() {
            let guard = vault.lock()?;
            vault.write_stats(&guard)?;
            if vault.root.join(META_FILE).exists() {
                let _ = fs::remove_file(vault.root.join(META_FILE));
            }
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

    fn write_stats(&self, state: &State) -> Result<()> {
        let stats = StatsFile {
            clock: state.clock,
            chunk_count: state.count,
            usage_bytes: state.usage,
        };
        let json = serde_json::to_vec(&stats)?;
        let tmp = self.root.join(format!("{STATS_FILE}.tmp"));
        let dest = self.root.join(STATS_FILE);
        fs::write(&tmp, json)?;
        if dest.exists() {
            let _ = fs::remove_file(&dest);
        }
        fs::rename(&tmp, &dest)?;
        Ok(())
    }

    fn ensure_bucket_hints(&self, state: &mut State) -> Result<()> {
        if state.bucket_hints.is_some() {
            return Ok(());
        }
        let mut hints = HashMap::new();
        for bucket in 0u8..=255 {
            let map = load_bucket_index(&self.root, bucket)?;
            if let Some(ts) = map.values().map(|(_, ts)| *ts).min() {
                hints.insert(bucket, ts);
            }
        }
        state.bucket_hints = Some(hints);
        Ok(())
    }

    fn evict_for_space(&self, state: &mut State, needed: u64) -> Result<()> {
        while state.usage.saturating_add(needed) > self.quota_bytes {
            self.ensure_bucket_hints(state)?;
            let Some(bucket) = state
                .bucket_hints
                .as_ref()
                .and_then(|hints| hints.iter().min_by_key(|(_, ts)| **ts).map(|(b, _)| *b))
            else {
                return Err(StorageError::ExceedsQuota {
                    chunk_id: String::new(),
                    size: needed,
                    quota: self.quota_bytes,
                });
            };
            let mut map = load_bucket_index(&self.root, bucket)?;
            loop {
                if state.usage.saturating_add(needed) <= self.quota_bytes {
                    break;
                }
                let Some(victim) = map
                    .iter()
                    .min_by_key(|(_, (_, ts))| *ts)
                    .map(|(id, (size, ts))| (*id, *size, *ts))
                else {
                    if let Some(hints) = state.bucket_hints.as_mut() {
                        hints.remove(&bucket);
                    }
                    break;
                };
                let (id, _size, _ts) = victim;
                let hex = hex_encode(&id);
                let path = self.root.join(&hex[..2]).join(&hex);
                if let Ok(meta) = fs::metadata(&path) {
                    fs::remove_file(&path)?;
                    state.usage = state.usage.saturating_sub(meta.len());
                    state.count = state.count.saturating_sub(1);
                }
                map.remove(&id);
                let next_min = map.values().map(|(_, ts)| *ts).min();
                let other_min = state.bucket_hints.as_ref().and_then(|hints| {
                    hints
                        .iter()
                        .filter(|(b, _)| **b != bucket)
                        .map(|(_, ts)| *ts)
                        .min()
                });
                match next_min {
                    Some(ts) => {
                        if let Some(hints) = state.bucket_hints.as_mut() {
                            hints.insert(bucket, ts);
                        }
                        if state.usage.saturating_add(needed) <= self.quota_bytes {
                            break;
                        }
                        if let Some(other) = other_min {
                            if ts > other {
                                break;
                            }
                        }
                    }
                    None => {
                        if let Some(hints) = state.bucket_hints.as_mut() {
                            hints.remove(&bucket);
                        }
                        break;
                    }
                }
            }
            let index_path = self.root.join(format!("{bucket:02x}")).join(INDEX_FILE);
            if map.is_empty() {
                let _ = fs::remove_file(index_path);
            } else {
                write_bucket_index(&self.root, bucket, &map)?;
            }
        }
        Ok(())
    }

    /// Stores a chunk after verifying that its BLAKE3 digest matches `chunk_id`.
    ///
    /// Evicts least-recently-used chunks when the quota would be exceeded.
    pub fn put_chunk(&self, chunk_id: &str, data: &[u8]) -> Result<()> {
        self.put_chunk_inner(chunk_id, data, true)
    }

    /// Stores a chunk without rewriting stats for every chunk. Call
    /// [`Self::flush_meta`] after a batch.
    pub fn put_chunk_deferred(&self, chunk_id: &str, data: &[u8]) -> Result<()> {
        self.put_chunk_inner(chunk_id, data, false)
    }

    /// Persists accumulated counters after deferred writes.
    pub fn flush_meta(&self) -> Result<()> {
        let state = self.lock()?;
        self.write_stats(&state)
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

        let bucket = bucket_of(chunk_id);
        let bucket_dir = self.root.join(&chunk_id[..2]);
        fs::create_dir_all(&bucket_dir)?;
        let tmp = bucket_dir.join(format!(".{chunk_id}.tmp"));
        let dest = bucket_dir.join(chunk_id);
        fs::write(&tmp, data)?;
        let result = (|| -> Result<()> {
            let mut state = self.lock()?;

            let existing_len = fs::metadata(&dest)
                .ok()
                .filter(|m| m.is_file())
                .map(|m| m.len());
            if existing_len == Some(size) {
                let _ = fs::remove_file(&tmp);
                state.clock += 1;
                let clock = state.clock;
                if bucket_dir.join(INDEX_FILE).exists() {
                    if let Some(id) = hex_decode(chunk_id) {
                        let _ = append_index_record(&self.root, bucket, &id, clock, size, true);
                    }
                }
                if persist_meta {
                    self.write_stats(&state)?;
                }
                return Ok(());
            }
            if let Some(old) = existing_len {
                state.usage = state.usage.saturating_sub(old);
                state.count = state.count.saturating_sub(1);
            }
            if let Err(e) = self.evict_for_space(&mut state, size) {
                if let Some(old) = existing_len {
                    state.usage = state.usage.saturating_add(old);
                    state.count = state.count.saturating_add(1);
                }
                return Err(match e {
                    StorageError::ExceedsQuota { .. } => StorageError::ExceedsQuota {
                        chunk_id: chunk_id.to_string(),
                        size,
                        quota: self.quota_bytes,
                    },
                    other => other,
                });
            }
            if dest.exists() {
                fs::remove_file(&dest)?;
            }
            fs::rename(&tmp, &dest)?;

            ensure_index_before_append(&self.root, bucket)?;
            if let Some(id) = hex_decode(chunk_id) {
                state.clock += 1;
                let clock = state.clock;
                append_index_record(&self.root, bucket, &id, clock, size, true)?;
            }
            state.usage = state.usage.saturating_add(size);
            state.count = state.count.saturating_add(1);
            let clock = state.clock;
            if let Some(hints) = state.bucket_hints.as_mut() {
                hints
                    .entry(bucket)
                    .and_modify(|ts| *ts = (*ts).min(clock))
                    .or_insert(clock);
            }
            if persist_meta {
                self.write_stats(&state)?;
            }
            Ok(())
        })();
        if result.is_err() && tmp.exists() {
            let _ = fs::remove_file(&tmp);
        }
        result
    }

    /// Returns the chunk if present, refreshing its LRU timestamp.
    ///
    /// A corrupted file on disk is removed and reported as [`StorageError::HashMismatch`].
    pub fn get_chunk(&self, chunk_id: &str) -> Result<Option<Vec<u8>>> {
        validate_chunk_id(chunk_id)?;
        let mut state = self.lock()?;
        let path = self.chunk_path(chunk_id);
        let data = match fs::read(&path) {
            Ok(data) => data,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };

        if blake3::hash(&data).to_hex().to_string() != chunk_id {
            let _ = fs::remove_file(&path);
            state.usage = state.usage.saturating_sub(data.len() as u64);
            state.count = state.count.saturating_sub(1);
            self.write_stats(&state)?;
            return Err(StorageError::HashMismatch(chunk_id.to_string()));
        }

        state.clock += 1;
        let clock = state.clock;
        let bucket = bucket_of(chunk_id);
        let bucket_dir = self.root.join(&chunk_id[..2]);
        if bucket_dir.join(INDEX_FILE).exists() {
            if let Some(id) = hex_decode(chunk_id) {
                let _ = append_index_record(&self.root, bucket, &id, clock, data.len() as u64, true);
            }
        }
        Ok(Some(data))
    }

    pub fn contains(&self, chunk_id: &str) -> Result<bool> {
        validate_chunk_id(chunk_id)?;
        Ok(self.chunk_path(chunk_id).is_file())
    }

    pub fn remove_chunk(&self, chunk_id: &str) -> Result<bool> {
        validate_chunk_id(chunk_id)?;
        let mut state = self.lock()?;
        let path = self.chunk_path(chunk_id);
        let Ok(meta) = fs::metadata(&path) else {
            return Ok(false);
        };
        if !meta.is_file() {
            return Ok(false);
        }
        fs::remove_file(&path)?;
        state.usage = state.usage.saturating_sub(meta.len());
        state.count = state.count.saturating_sub(1);
        let bucket = bucket_of(chunk_id);
        let bucket_dir = self.root.join(&chunk_id[..2]);
        if bucket_dir.join(INDEX_FILE).exists() {
            if let Some(id) = hex_decode(chunk_id) {
                let _ = append_index_record(&self.root, bucket, &id, 0, 0, false);
            }
        }
        self.write_stats(&state)?;
        Ok(true)
    }

    pub fn usage_bytes(&self) -> Result<u64> {
        Ok(self.lock()?.usage)
    }

    pub fn chunk_count(&self) -> Result<usize> {
        Ok(self.lock()?.count)
    }

    pub fn list_chunk_ids(&self) -> Result<Vec<String>> {
        let mut ids = Vec::new();
        if !self.root.is_dir() {
            return Ok(ids);
        }
        for bucket in fs::read_dir(&self.root)? {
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
            for entry in fs::read_dir(bucket.path())? {
                let entry = entry?;
                let name = entry.file_name();
                let Some(name) = name.to_str() else {
                    continue;
                };
                if validate_chunk_id(name).is_ok() {
                    ids.push(name.to_string());
                }
            }
        }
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
    fn legacy_meta_is_migrated_to_small_stats_without_full_map() {
        let dir = tempfile::tempdir().unwrap();
        let (a_id, a) = chunk(b"legacy chunk a");
        let (b_id, b) = chunk(b"legacy chunk b");
        for (id, data) in [(&a_id, &a), (&b_id, &b)] {
            let bucket = dir.path().join(&id[..2]);
            fs::create_dir_all(&bucket).unwrap();
            fs::write(bucket.join(id), data).unwrap();
        }
        let meta = format!(
            "{{\"clock\":42,\"entries\":{{\"{a_id}\":{{\"size\":{},\"last_used\":11}},\"{b_id}\":{{\"size\":{},\"last_used\":22}}}}}}",
            a.len(),
            b.len()
        );
        fs::write(dir.path().join(META_FILE), meta).unwrap();
        let vault = Vault::open(dir.path(), 1024).unwrap();
        assert_eq!(vault.chunk_count().unwrap(), 2);
        assert_eq!(vault.usage_bytes().unwrap(), (a.len() + b.len()) as u64);
        assert!(!dir.path().join(META_FILE).exists());
        assert!(dir.path().join(STATS_FILE).exists());
        assert_eq!(vault.get_chunk(&a_id).unwrap(), Some(a));
        assert_eq!(vault.get_chunk(&b_id).unwrap(), Some(b));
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
