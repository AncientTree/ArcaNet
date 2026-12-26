//! Local manifest library indexing, caching, filtering, and vault/dashboard statistics.

use arcanet_config::Config;
use arcanet_core::{BookMetadata, ManifestEnvelope};
use std::path::{Path, PathBuf};

#[derive(Clone)]
pub(crate) struct BookRow {
    pub(crate) original_filename: String,
    pub(crate) title: String,
    pub(crate) author: String,
    pub(crate) format: String,
    pub(crate) size: u64,
    pub(crate) md5: String,
    pub(crate) duxiu_ssid: String,
    pub(crate) book_id: String,
}

pub(crate) fn basename_of_path(path: &str) -> Option<String> {
    let name = path.rsplit(['/', '\\']).next()?.trim();
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

pub(crate) const KNOWN_FORMAT_EXTS: &[&str] = &[
    "pdf", "epub", "txt", "djvu", "mobi", "azw3", "azw", "zip", "rar", "7z", "cbz", "cbr", "cfb",
    "doc", "docx", "rtf", "html", "htm", "xml", "jpg", "jpeg", "png", "gif", "bin",
];

pub(crate) fn plausible_format_ext(ext: &str) -> Option<String> {
    let ext = ext.trim().trim_start_matches('.').to_ascii_lowercase();
    if !ext.is_empty() && ext.len() <= 8 && ext.bytes().all(|b| b.is_ascii_alphanumeric()) {
        Some(ext)
    } else {
        None
    }
}

pub(crate) fn infer_book_format(metadata: &BookMetadata) -> String {
    if let Some(format) = &metadata.format {
        if let Some(ext) = plausible_format_ext(format) {
            if ext != "bin" {
                return ext.to_ascii_uppercase();
            }
        }
    }
    if let Some(original) = &metadata.original_filename {
        if let Some(ext) = Path::new(original)
            .extension()
            .and_then(|e| e.to_str())
            .and_then(plausible_format_ext)
        {
            if ext != "bin" {
                return ext.to_ascii_uppercase();
            }
        }
    }
    for source in &metadata.sources {
        if let Some(filepath) = &source.filepath {
            if let Some(ext) = Path::new(filepath)
                .extension()
                .and_then(|e| e.to_str())
                .and_then(plausible_format_ext)
            {
                if ext != "bin" {
                    return ext.to_ascii_uppercase();
                }
            }
        }
    }
    if let Some(ext) = Path::new(metadata.title.trim())
        .extension()
        .and_then(|e| e.to_str())
        .and_then(plausible_format_ext)
    {
        if KNOWN_FORMAT_EXTS.contains(&ext.as_str()) && ext != "bin" {
            return ext.to_ascii_uppercase();
        }
    }
    "未知".to_string()
}

pub(crate) fn filter_books(all: &[BookRow], query: &str) -> Vec<BookRow> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return all.to_vec();
    }
    all.iter()
        .filter(|row| {
            row.original_filename.to_lowercase().contains(&q)
                || row.title.to_lowercase().contains(&q)
                || row.author.to_lowercase().contains(&q)
                || row.md5.to_lowercase().contains(&q)
                || row.duxiu_ssid.to_lowercase().contains(&q)
                || row.book_id.to_lowercase().contains(&q)
        })
        .cloned()
        .collect()
}

pub(crate) fn load_books(config: &Config) -> Vec<BookRow> {
    let dir = config.manifest_dir();
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    for entry in rd.filter_map(|e| e.ok()) {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        if let Ok(env) = ManifestEnvelope::from_json(&text) {
            let format = infer_book_format(&env.metadata);
            let original_filename = env
                .metadata
                .original_filename
                .clone()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    env.metadata
                        .sources
                        .iter()
                        .find_map(|s| s.filepath.as_deref().and_then(basename_of_path))
                })
                .unwrap_or_else(|| {
                    if env.metadata.title.trim().is_empty() {
                        format!(
                            "{}.{}",
                            &env.core.book_id[..env.core.book_id.len().min(12)],
                            format.to_lowercase()
                        )
                    } else {
                        env.metadata.title.trim().to_string()
                    }
                });
            rows.push(BookRow {
                original_filename,
                title: env.metadata.title,
                author: env.metadata.author,
                format,
                size: env.core.original_size,
                md5: env.metadata.md5.unwrap_or_default(),
                duxiu_ssid: env.metadata.duxiu_ssid.unwrap_or_default(),
                book_id: env.core.book_id,
            });
        }
    }
    rows.sort_by(|a, b| {
        a.original_filename
            .to_lowercase()
            .cmp(&b.original_filename.to_lowercase())
            .then_with(|| a.book_id.cmp(&b.book_id))
    });
    rows
}

pub(crate) const BOOKS_CACHE_FILE: &str = ".desktop_books_cache.json";

pub(crate) fn books_cache_path(config: &Config) -> PathBuf {
    config.identity.data_dir.join(BOOKS_CACHE_FILE)
}

pub(crate) fn read_books_cache(path: &Path, manifest_dir: &Path) -> Option<Vec<BookRow>> {
    let text = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let cached_dir = value.get("manifest_dir")?.as_str()?;
    if cached_dir != manifest_dir.to_string_lossy() {
        return None;
    }
    let items = value.get("rows")?.as_array()?;
    let mut rows = Vec::with_capacity(items.len());
    for item in items {
        let get = |key: &str| -> Option<String> {
            item.get(key)
                .and_then(|v| v.as_str())
                .map(str::to_string)
        };
        rows.push(BookRow {
            original_filename: get("original_filename")?,
            title: get("title")?,
            author: get("author")?,
            format: get("format")?,
            size: item.get("size")?.as_u64()?,
            md5: get("md5")?,
            duxiu_ssid: get("duxiu_ssid")?,
            book_id: get("book_id")?,
        });
    }
    Some(rows)
}

pub(crate) fn write_books_cache(path: &Path, manifest_dir: &Path, rows: &[BookRow]) {
    let items: Vec<serde_json::Value> = rows
        .iter()
        .map(|row| {
            serde_json::json!({
                "original_filename": row.original_filename,
                "title": row.title,
                "author": row.author,
                "format": row.format,
                "size": row.size,
                "md5": row.md5,
                "duxiu_ssid": row.duxiu_ssid,
                "book_id": row.book_id,
            })
        })
        .collect();
    let payload = serde_json::json!({
        "manifest_dir": manifest_dir.to_string_lossy(),
        "rows": items,
    });
    let Ok(text) = serde_json::to_string(&payload) else {
        return;
    };
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, text).is_ok() {
        if path.exists() {
            let _ = std::fs::remove_file(path);
        }
        let _ = std::fs::rename(&tmp, path);
    }
}

pub(crate) fn load_books_cached(config: &Config) -> Vec<BookRow> {
    let manifest_dir = config.manifest_dir();
    let cache_path = books_cache_path(config);
    let manifest_mtime = std::fs::metadata(&manifest_dir)
        .and_then(|meta| meta.modified())
        .ok();
    let cache_mtime = std::fs::metadata(&cache_path)
        .and_then(|meta| meta.modified())
        .ok();
    if let (Some(manifest_mtime), Some(cache_mtime)) = (manifest_mtime, cache_mtime) {
        if cache_mtime >= manifest_mtime {
            if let Some(rows) = read_books_cache(&cache_path, &manifest_dir) {
                return rows;
            }
        }
    }
    let rows = load_books(config);
    if manifest_dir.is_dir() {
        write_books_cache(&cache_path, &manifest_dir, &rows);
    }
    rows
}

pub(crate) fn read_peer_id(data_dir: &Path) -> Option<String> {
    let bytes = std::fs::read(data_dir.join("identity.key")).ok()?;
    let keypair = libp2p_identity::Keypair::from_protobuf_encoding(&bytes).ok()?;
    Some(libp2p_identity::PeerId::from(keypair.public()).to_string())
}

pub(crate) fn is_hex64(name: &str) -> bool {
    name.len() == 64
        && name
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Fast path: summarize `vault/.meta.json` without keeping the whole map in memory.
/// The vault metadata is maintained by the node on every chunk put/remove; when it
/// is unavailable we fall back to scanning the bucket directories.
pub(crate) fn scan_vault_meta(root: &Path) -> Option<(usize, u64)> {
    use std::io::{BufReader, Read};
    let meta_path = root.join(".meta.json");
    let file = std::fs::File::open(&meta_path).ok()?;
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    const NEEDLE: &[u8] = b"\"size\":";
    #[derive(Clone, Copy)]
    enum State {
        Search(usize),
        SkipWs,
        Digits(u64),
    }
    let mut state = State::Search(0);
    let mut count = 0usize;
    let mut bytes = 0u64;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        for &b in &buf[..n] {
            state = match state {
                State::Search(matched) => {
                    if b == NEEDLE[matched] {
                        if matched + 1 == NEEDLE.len() {
                            State::SkipWs
                        } else {
                            State::Search(matched + 1)
                        }
                    } else if b == NEEDLE[0] {
                        State::Search(1)
                    } else {
                        State::Search(0)
                    }
                }
                State::SkipWs => {
                    if b.is_ascii_whitespace() {
                        State::SkipWs
                    } else if b.is_ascii_digit() {
                        State::Digits((b - b'0') as u64)
                    } else if b == NEEDLE[0] {
                        State::Search(1)
                    } else {
                        State::Search(0)
                    }
                }
                State::Digits(value) => {
                    if b.is_ascii_digit() {
                        State::Digits(
                            value
                                .saturating_mul(10)
                                .saturating_add((b - b'0') as u64),
                        )
                    } else {
                        count += 1;
                        bytes = bytes.saturating_add(value);
                        if b == NEEDLE[0] {
                            State::Search(1)
                        } else {
                            State::Search(0)
                        }
                    }
                }
            };
        }
    }
    if let State::Digits(value) = state {
        count += 1;
        bytes = bytes.saturating_add(value);
    }
    if count == 0 {
        None
    } else {
        Some((count, bytes))
    }
}

pub(crate) fn scan_vault_stats(root: &Path) -> Option<(usize, u64)> {
    let text = std::fs::read_to_string(root.join(".stats.json")).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let count = value.get("chunk_count")?.as_u64()? as usize;
    let bytes = value.get("usage_bytes")?.as_u64()?;
    Some((count, bytes))
}

pub(crate) fn scan_vault(data_dir: &Path) -> (usize, u64) {
    let root = data_dir.join("vault");
    if let Some(stats) = scan_vault_stats(&root) {
        return stats;
    }
    if let Some(stats) = scan_vault_meta(&root) {
        return stats;
    }
    let Ok(buckets) = std::fs::read_dir(&root) else {
        return (0, 0);
    };
    let mut count = 0usize;
    let mut bytes = 0u64;
    for bucket in buckets.filter_map(|e| e.ok()) {
        let path = bucket.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = bucket.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if name.len() != 2 || !name.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let Ok(files) = std::fs::read_dir(&path) else {
            continue;
        };
        for file in files.filter_map(|e| e.ok()) {
            let path = file.path();
            let Some(name) = file.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if is_hex64(&name) && path.is_file() {
                if let Ok(meta) = path.metadata() {
                    count += 1;
                    bytes += meta.len();
                }
            }
        }
    }
    (count, bytes)
}

pub(crate) fn count_manifest_blobs(data_dir: &Path) -> usize {
    let root = data_dir.join("manifest_blobs");
    let Ok(entries) = std::fs::read_dir(&root) else {
        return 0;
    };
    entries
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_str().map(is_hex64).unwrap_or(false))
        .count()
}

#[derive(Clone, Default)]
pub(crate) struct DashboardStats {
    pub(crate) books: usize,
    pub(crate) total_size: u64,
    pub(crate) missing_titles: usize,
    pub(crate) duxiu_count: usize,
    pub(crate) md5_count: usize,
    pub(crate) vault_chunks: usize,
    pub(crate) vault_bytes: u64,
    pub(crate) quota_bytes: u64,
    pub(crate) manifest_blobs: usize,
    pub(crate) peer_id: Option<String>,
}

pub(crate) fn compute_dashboard(config: &Config, books: &[BookRow]) -> DashboardStats {
    let (vault_chunks, vault_bytes) = scan_vault(&config.identity.data_dir);
    DashboardStats {
        books: books.len(),
        total_size: books.iter().map(|b| b.size).sum(),
        missing_titles: books
            .iter()
            .filter(|b| b.title.trim().is_empty() || b.title.starts_with("aacid__"))
            .count(),
        duxiu_count: books.iter().filter(|b| !b.duxiu_ssid.is_empty()).count(),
        md5_count: books.iter().filter(|b| !b.md5.is_empty()).count(),
        vault_chunks,
        vault_bytes,
        quota_bytes: config.network.quota_bytes,
        manifest_blobs: count_manifest_blobs(&config.identity.data_dir),
        peer_id: read_peer_id(&config.identity.data_dir),
    }
}
