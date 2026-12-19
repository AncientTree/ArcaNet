//! Local import of ATor / Anna's Archive `upload_files` data packs into the
//! canonical ArcaNet storage (deterministic chunks + manifest store).
//!
//! Each torrent file is the raw uploaded file named by its `upload_files`
//! aacid. Extension / original path / md5 / filesize come from the optional
//! `upload_files` AAC metadata JSONL (`annas_archive_meta__aacid__upload_files__*.jsonl[.seekable.zst]`).

use anyhow::{bail, Context, Result};
use arcanet_core::{encode_book, BookMetadata, ManifestEnvelope, SourceRef};
use arcanet_storage::Vault;
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

const SOURCE_NAME: &str = "annas_archive/upload_files";

#[derive(Debug, Clone)]
pub struct ImportOptions {
    pub path: PathBuf,
    pub metadata: Option<PathBuf>,
    pub max_file_size: u64,
    pub limit: Option<usize>,
    pub dry_run: bool,
}

#[derive(Debug, Clone, Default)]
struct MetaRecord {
    md5: Option<String>,
    filesize: Option<u64>,
    filepath: Option<String>,
}

fn collect_files(path: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    if path.is_file() {
        files.push(path.to_path_buf());
    } else if path.is_dir() {
        for entry in
            fs::read_dir(path).with_context(|| format!("读取导入目录失败: {}", path.display()))?
        {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.')
                || name.ends_with(".torrent")
                || name.ends_with(".tmp")
                || name.ends_with(".xltd")
            {
                continue;
            }
            files.push(entry.path());
        }
    } else {
        bail!("导入路径不存在: {}", path.display());
    }
    files.sort();
    Ok(files)
}

fn open_metadata_reader(path: &Path) -> Result<Box<dyn BufRead>> {
    let file =
        File::open(path).with_context(|| format!("打开元数据文件失败: {}", path.display()))?;
    let file = BufReader::new(file);
    if path.to_string_lossy().ends_with(".zst") {
        let decoder = zstd::stream::read::Decoder::new(file)
            .with_context(|| format!("初始化 zstd 解码失败: {}", path.display()))?;
        Ok(Box::new(BufReader::new(decoder)))
    } else {
        Ok(Box::new(file))
    }
}

fn load_metadata(path: &Path, targets: &HashSet<String>) -> Result<HashMap<String, MetaRecord>> {
    let reader = open_metadata_reader(path)?;
    let mut map = HashMap::new();
    for line in reader.lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let value: serde_json::Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let Some(aacid) = value.get("aacid").and_then(|v| v.as_str()) else {
            continue;
        };
        if !targets.is_empty() && !targets.contains(aacid) {
            continue;
        }
        let md = value.get("metadata");
        let md5 = md
            .and_then(|m| m.get("md5"))
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        let filesize = md.and_then(|m| m.get("filesize")).and_then(|v| v.as_u64());
        let filepath_from_b64 = md
            .and_then(|m| m.get("filepath_raw_base64"))
            .and_then(|v| v.as_str())
            .and_then(|b64| BASE64.decode(b64).ok())
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
        let filepath = filepath_from_b64.or_else(|| {
            md.and_then(|m| m.get("filepath"))
                .and_then(|v| v.as_str())
                .map(String::from)
        });
        map.insert(
            aacid.to_string(),
            MetaRecord {
                md5,
                filesize,
                filepath,
            },
        );
    }
    Ok(map)
}

fn detect_type_hint(data: &[u8], meta_filepath: Option<&str>) -> String {
    if let Some(p) = meta_filepath {
        if let Some(ext) = Path::new(p).extension().and_then(|e| e.to_str()) {
            if !ext.is_empty() {
                return ext.to_ascii_lowercase();
            }
        }
    }
    if data.starts_with(b"AT&TFORM") {
        "djvu".into()
    } else if data.starts_with(b"%PDF") {
        "pdf".into()
    } else if data.starts_with(b"PK\x03\x04") {
        "zip".into()
    } else if data.starts_with(b"\xff\xd8\xff") {
        "jpg".into()
    } else if data.starts_with(b"\x89PNG") {
        "png".into()
    } else if data.starts_with(b"GIF8") {
        "gif".into()
    } else if data.starts_with(b"\xd0\xcf\x11\xe0") {
        "cfb".into()
    } else if data.starts_with(b"{\\rtf") {
        "rtf".into()
    } else if data.starts_with(b"<html")
        || data.starts_with(b"<!DOCTYPE")
        || data.starts_with(b"<?xml")
    {
        "html/xml".into()
    } else if data.starts_with(&[0x37, 0x7a, 0xbc, 0xaf, 0x27, 0x1c]) {
        "7z".into()
    } else if data.starts_with(b"Rar!") {
        "rar".into()
    } else if std::str::from_utf8(data).is_ok() {
        "txt".into()
    } else {
        "bin".into()
    }
}

fn write_atomic(path: &Path, content: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, content)?;
    if path.exists() {
        let _ = fs::remove_file(path);
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

fn short_id(id: &str) -> &str {
    &id[..id.len().min(12)]
}

pub fn run_import(manifest_dir: &Path, vault: &Vault, options: ImportOptions) -> Result<()> {
    let files = collect_files(&options.path)?;
    let targets: HashSet<String> = files
        .iter()
        .filter_map(|p| p.file_name().and_then(|n| n.to_str()).map(String::from))
        .collect();
    let metadata = match &options.metadata {
        Some(path) => load_metadata(path, &targets)
            .with_context(|| format!("加载元数据失败: {}", path.display()))?,
        None => HashMap::new(),
    };
    if options.metadata.is_some() {
        println!(
            "已加载元数据 {} 条（匹配目标文件 {} 个）",
            metadata.len(),
            targets.len()
        );
    }
    fs::create_dir_all(manifest_dir)?;

    let mut scanned = 0usize;
    let mut imported = 0usize;
    let mut skipped_existing = 0usize;
    let mut skipped_large = 0usize;
    let mut skipped_quota = 0usize;
    let mut errors = 0usize;

    for (index, file) in files.iter().enumerate() {
        if let Some(limit) = options.limit {
            if index >= limit {
                break;
            }
        }
        scanned += 1;
        let name = file
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("unknown")
            .to_string();
        let meta = metadata.get(&name);

        let file_size = match fs::metadata(file) {
            Ok(m) => m.len(),
            Err(e) => {
                errors += 1;
                println!("[Import][跳过] {name}: 无法读取文件信息: {e}");
                continue;
            }
        };
        if let Some(expected) = meta.and_then(|m| m.filesize) {
            if expected != file_size {
                errors += 1;
                println!(
                    "[Import][跳过] {name}: filesize 不匹配（本地 {file_size}, 元数据 {expected}）"
                );
                continue;
            }
        }
        if file_size > options.max_file_size {
            skipped_large += 1;
            println!(
                "[Import][跳过] {name}: 文件 {file_size} 字节超过当前上限 {} 字节（整文件内存编码限制）",
                options.max_file_size
            );
            continue;
        }

        let data = match fs::read(file) {
            Ok(data) => data,
            Err(e) => {
                errors += 1;
                println!("[Import][跳过] {name}: 读取失败: {e}");
                continue;
            }
        };
        let encoded = match encode_book(&data) {
            Ok(encoded) => encoded,
            Err(e) => {
                errors += 1;
                println!("[Import][跳过] {name}: 编码失败: {e}");
                continue;
            }
        };
        if let Some(expected_md5) = meta.and_then(|m| m.md5.as_deref()) {
            if !encoded.md5.eq_ignore_ascii_case(expected_md5) {
                errors += 1;
                println!(
                    "[Import][跳过] {name}: md5 不匹配（计算 {}, 元数据 {}）",
                    encoded.md5, expected_md5
                );
                continue;
            }
        }

        let type_hint = detect_type_hint(&data, meta.and_then(|m| m.filepath.as_deref()));
        let book_id = encoded.manifest.book_id.clone();
        let manifest_path = manifest_dir.join(format!("{book_id}.json"));
        let source = SourceRef {
            source: SOURCE_NAME.to_string(),
            aacid: Some(name.clone()),
            filepath: meta.and_then(|m| m.filepath.clone()),
            md5: Some(encoded.md5.clone()),
            filesize: Some(file_size),
        };

        if manifest_path.exists() {
            // Same content already imported: only merge provenance/title.
            let meta_title = meta
                .and_then(|m| m.filepath.as_deref())
                .and_then(|p| Path::new(p).file_stem())
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .map(String::from);
            if let Ok(json) = fs::read_to_string(&manifest_path) {
                if let Ok(mut envelope) = ManifestEnvelope::from_json(&json) {
                    let mut changed = false;
                    if let Some(title) = &meta_title {
                        if envelope.metadata.title.is_empty()
                            || envelope.metadata.title.starts_with("aacid__")
                        {
                            envelope.metadata.title = title.clone();
                            changed = true;
                        }
                    }
                    let already = envelope
                        .metadata
                        .sources
                        .iter()
                        .any(|s| s.source == source.source && s.aacid == source.aacid);
                    if !already {
                        envelope.metadata.sources.push(source);
                        changed = true;
                    }
                    if changed {
                        if let Ok(updated) = envelope.to_json() {
                            let _ = write_atomic(&manifest_path, &updated);
                        }
                    }
                }
            }
            skipped_existing += 1;
            println!(
                "[Import][已存在] {name} -> book_id={} ({} 字节, 类型提示 {type_hint})",
                short_id(&book_id),
                file_size
            );
            continue;
        }

        let needed: u64 = encoded.chunks.iter().map(|c| c.data.len() as u64).sum();
        let usage = vault.usage_bytes()?;
        if usage.saturating_add(needed) > vault.quota_bytes() {
            skipped_quota += 1;
            println!(
                "[Import][配额不足跳过] {name}: 需要 {} 字节，当前用量 {} / 配额 {}",
                needed,
                usage,
                vault.quota_bytes()
            );
            continue;
        }
        if options.dry_run {
            imported += 1;
            println!(
                "[Import][dry-run] {name} -> book_id={} size={} type={type_hint} md5={} 需占用 {} 字节",
                short_id(&book_id),
                file_size,
                encoded.md5,
                needed
            );
            continue;
        }

        for chunk in &encoded.chunks {
            vault
                .put_chunk(&chunk.id, &chunk.data)
                .with_context(|| format!("写入本地分片 {} 失败", short_id(&chunk.id)))?;
        }

        let title = meta
            .and_then(|m| m.filepath.as_deref())
            .and_then(|p| Path::new(p).file_stem())
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| name.clone());
        let metadata_record = BookMetadata {
            title,
            author: String::new(),
            md5: Some(encoded.md5.clone()),
            sha256: Some(encoded.sha256.clone()),
            sources: vec![source],
        };
        let envelope = ManifestEnvelope::new(encoded.manifest, metadata_record)?;
        write_atomic(&manifest_path, &envelope.to_json()?)?;
        imported += 1;
        println!(
            "[Import] {name} -> book_id={} manifest_id={} size={} type={type_hint} md5={} chunks={}",
            book_id,
            envelope.manifest_id,
            file_size,
            encoded.md5,
            encoded.chunks.len()
        );
    }

    println!();
    println!(
        "导入完成: 扫描 {scanned} 个文件，新导入 {imported}，已存在 {skipped_existing}，超大小跳过 {skipped_large}，配额不足跳过 {skipped_quota}，失败 {errors}"
    );
    println!(
        "Vault: {}/{} 分片，用量 {} / {} 字节",
        vault.chunk_count()?,
        vault.list_chunk_ids()?.len(),
        vault.usage_bytes()?,
        vault.quota_bytes()
    );
    Ok(())
}
