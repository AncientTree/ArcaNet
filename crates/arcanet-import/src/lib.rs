//! Local import of ATor / Anna's Archive `upload_files` data packs into the
//! canonical ArcaNet storage (deterministic chunks + manifest store).
//!
//! Each torrent file is the raw uploaded file named by its `upload_files`
//! aacid. Metadata is taken from the optional AAC dumps (all auto-detected):
//!
//! - `annas_archive_meta__aacid__upload_files__*.jsonl[.zst]`
//!   (`aacid -> data_folder / md5 / filesize / filepath`)
//! - `annas_archive_meta__aacid__upload_records__*.jsonl[.zst]`
//!   (`md5 -> filepath / exiftool_output.Title / pikepdf_docinfo /Title ...`, plus `duxiu_ssid`)
//! - `annas_archive_meta__aacid__duxiu_records__*.jsonl[.zst]`
//!   (`duxiu_ssid -> record.title / record.author`, linked via the upload filepath)
//!
//! `--metadata` accepts files or directories and may be repeated. The record
//! layout and title/author precedence follow Anna's Archive
//! `allthethings/page/sources/upload.py` and `duxiu.py`.

use anyhow::{bail, Context, Result};
use arcanet_core::{
    canonical_shard_size, chunk_id_of, encode_book_chunks, BookMetadata, CoreError,
    ManifestEnvelope, SourceRef, DEFAULT_DATA_SHARDS, DEFAULT_PARITY_SHARDS, GCM_TAG_LEN,
};
use arcanet_storage::Vault;
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use md5::{Digest, Md5};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

const SOURCE_UPLOAD_FILES: &str = "annas_archive/upload_files";
const SOURCE_UPLOAD_RECORDS: &str = "annas_archive/upload_records";
const SOURCE_DUXIU_RECORDS: &str = "annas_archive/duxiu_records";
const SOURCE_DUXIU_FILES: &str = "annas_archive/duxiu_files";

#[derive(Debug, Clone)]
pub struct ImportOptions {
    pub path: PathBuf,
    pub metadata: Vec<PathBuf>,
    pub max_file_size: u64,
    pub limit: Option<usize>,
    pub dry_run: bool,
    /// Optional TSV cache (`md5\tsize\tfilename`) to skip re-reading large
    /// source files just to compute md5 on repeated imports.
    pub md5_cache: Option<PathBuf>,
}

/// Progress snapshot emitted by [`run_import_with_progress`].
#[derive(Debug, Clone, Default)]
pub struct ImportProgress {
    pub phase: &'static str,
    pub current: usize,
    pub total: usize,
    pub imported: usize,
    pub failed: usize,
    pub skipped_existing: usize,
    pub skipped_large: usize,
    pub skipped_quota: usize,
    pub current_file: Option<String>,
}

/// Final counts returned by [`run_import`] / [`run_import_with_progress`].
#[derive(Debug, Clone, Default)]
pub struct ImportReport {
    pub scanned: usize,
    pub imported: usize,
    pub skipped_existing: usize,
    pub skipped_large: usize,
    pub skipped_quota: usize,
    pub errors: usize,
    /// Newly imported (book_id, md5) pairs, used for ledger import claims.
    pub imported_books: Vec<(String, String)>,
}

impl ImportReport {
    pub fn summary(&self) -> String {
        format!(
            "扫描 {}，新导入 {}，已存在 {}，超大小跳过 {}，配额不足跳过 {}，失败 {}",
            self.scanned,
            self.imported,
            self.skipped_existing,
            self.skipped_large,
            self.skipped_quota,
            self.errors
        )
    }
}

#[derive(Debug, Clone, Default)]
struct FileMeta {
    md5: Option<String>,
    filesize: Option<u64>,
    filepath: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct RecordMeta {
    aacid: String,
    filepath: Option<String>,
    title: Option<String>,
    author: Option<String>,
    duxiu_ssid: Option<String>,
    duxiu_aacid: Option<String>,
}

#[derive(Debug, Clone)]
struct DuxiuMeta {
    aacid: String,
    title: Option<String>,
    author: Option<String>,
}

#[derive(Debug, Clone)]
struct DuxiuFileMeta {
    aacid: String,
    filesize: Option<u64>,
}

#[derive(Debug, Default)]
struct MetadataIndex {
    upload_files: HashMap<String, FileMeta>,
    upload_records: HashMap<String, RecordMeta>,
    duxiu_records: HashMap<String, DuxiuMeta>,
    /// Keyed by both `md5` and `original_md5` from duxiu_files records.
    duxiu_files: HashMap<String, DuxiuFileMeta>,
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

fn expand_metadata_paths(paths: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for p in paths {
        if p.is_dir() {
            let mut entries: Vec<PathBuf> = fs::read_dir(p)
                .with_context(|| format!("读取元数据目录失败: {}", p.display()))?
                .filter_map(|e| e.ok())
                .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
                .map(|e| e.path())
                .filter(|path| {
                    path.file_name()
                        .and_then(|n| n.to_str())
                        .map(|n| n.contains(".jsonl"))
                        .unwrap_or(false)
                })
                .collect();
            entries.sort();
            out.extend(entries);
        } else if p.is_file() {
            out.push(p.clone());
        } else {
            bail!("元数据路径不存在: {}", p.display());
        }
    }
    Ok(out)
}

fn open_metadata_reader(path: &Path) -> Result<Box<dyn BufRead>> {
    let file =
        File::open(path).with_context(|| format!("打开元数据文件失败: {}", path.display()))?;
    let mut reader = BufReader::new(file);
    let is_zstd = {
        let head = reader
            .fill_buf()
            .with_context(|| format!("读取元数据文件头失败: {}", path.display()))?;
        head.starts_with(&[0x28, 0xb5, 0x2f, 0xfd])
    };
    if is_zstd {
        let decoder = zstd::stream::read::Decoder::new(reader)
            .with_context(|| format!("初始化 zstd 解码失败: {}", path.display()))?;
        Ok(Box::new(BufReader::new(decoder)))
    } else {
        Ok(Box::new(reader))
    }
}

fn basename_of_path(path: &str) -> Option<String> {
    let name = path.rsplit(['/', '\\']).next()?.trim();
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

fn json_str(value: Option<&serde_json::Value>) -> Option<String> {
    let text = match value? {
        serde_json::Value::String(s) => s.trim().to_string(),
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::Array(items) => {
            return items.iter().find_map(|item| json_str(Some(item)));
        }
        _ => return None,
    };
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

fn decode_b64_field(value: Option<&serde_json::Value>) -> Option<String> {
    let b64 = json_str(value)?;
    BASE64
        .decode(b64.as_bytes())
        .ok()
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn exiftool_field(md: &serde_json::Value, key: &str) -> Option<String> {
    json_str(md.get("exiftool_output").and_then(|v| v.get(key)))
}

fn pikepdf_field(md: &serde_json::Value, key: &str) -> Option<String> {
    json_str(md.get("pikepdf_docinfo").and_then(|v| v.get(key)))
}

/// Extract an 8-digit DuXiu SSID from a filepath following AA's
/// `extract_ssid_or_ssno_from_filepath` (underscore-prefixed matches first).
fn extract_duxiu_ssid(filepath: &str) -> Option<String> {
    let parts: Vec<&str> = filepath.split('/').collect();
    for part in parts.iter().rev() {
        if let Some(v) = find_8_digit_run(part, true) {
            return Some(v);
        }
    }
    for part in parts.iter().rev() {
        if let Some(v) = find_8_digit_run(part, false) {
            return Some(v);
        }
    }
    find_8_digit_run(filepath, true).or_else(|| find_8_digit_run(filepath, false))
}

fn find_8_digit_run(text: &str, require_underscore: bool) -> Option<String> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i - start == 8 && (!require_underscore || (start > 0 && bytes[start - 1] == b'_')) {
                return Some(text[start..i].to_string());
            }
        } else {
            i += 1;
        }
    }
    None
}

fn parse_record_meta(aacid: &str, md: &serde_json::Value) -> RecordMeta {
    let filepath = json_str(md.get("filepath"))
        .or_else(|| decode_b64_field(md.get("filepath_raw_base64")))
        .or_else(|| decode_b64_field(md.get("full_filepath_raw_base64")));

    // Order follows allthethings/page/sources/upload.py:
    // OPF (not parsed here) > exiftool Title > pikepdf /Title
    // author: OPF > exiftool Author > pikepdf /Author > exiftool Creator
    let title = exiftool_field(md, "Title").or_else(|| pikepdf_field(md, "/Title"));
    let author = exiftool_field(md, "Author")
        .or_else(|| pikepdf_field(md, "/Author"))
        .or_else(|| exiftool_field(md, "Creator"));

    let subcollection_is_duxiu =
        aacid.contains("upload_records_duxiu") || aacid.contains("woz9ts_duxiu");
    let duxiu_ssid = if subcollection_is_duxiu {
        filepath.as_deref().and_then(extract_duxiu_ssid)
    } else {
        None
    };

    RecordMeta {
        aacid: aacid.to_string(),
        filepath,
        title,
        author,
        duxiu_ssid,
        duxiu_aacid: None,
    }
}

fn parse_duxiu_record(md: &serde_json::Value) -> Option<(String, Option<String>, Option<String>)> {
    let rec = md.get("record")?;
    let id = json_str(md.get("id")).or_else(|| json_str(rec.get("id")));
    let ssid = id
        .as_deref()
        .and_then(|s| s.strip_prefix("duxiu_ssid_"))
        .map(String::from)
        .or_else(|| {
            json_str(rec.get("ss_id"))
                .filter(|s| s.len() == 8 && s.bytes().all(|b| b.is_ascii_digit()))
        })
        .or_else(|| {
            json_str(rec.get("ssno"))
                .filter(|s| s.len() == 8 && s.bytes().all(|b| b.is_ascii_digit()))
        })?;
    let title = json_str(rec.get("title"))
        .or_else(|| json_str(rec.get("common_title")))
        .or_else(|| json_str(rec.get("Title")))
        .or_else(|| json_str(rec.get("title_old")));
    let author = json_str(rec.get("author"))
        .or_else(|| json_str(rec.get("creator")))
        .or_else(|| json_str(rec.get("Creator")))
        .or_else(|| json_str(rec.get("author_old")));
    Some((ssid, title, author))
}

fn load_metadata(
    paths: &[PathBuf],
    targets: &HashSet<String>,
    target_md5s: &HashSet<String>,
) -> Result<MetadataIndex> {
    let files = expand_metadata_paths(paths)?;
    let mut index = MetadataIndex::default();
    let mut duxiu_files: Vec<PathBuf> = Vec::new();

    for path in &files {
        let incomplete = path.to_string_lossy().contains(".xltd");
        let reader = open_metadata_reader(path)?;
        let mut lines = reader.lines();
        loop {
            let line = match lines.next() {
                None => break,
                Some(Ok(line)) => line,
                Some(Err(_)) if incomplete => {
                    eprintln!(
                        "[Import] 元数据文件尚未下载完整，读取到截断处结束: {}",
                        path.display()
                    );
                    break;
                }
                Some(Err(e)) => {
                    return Err(e)
                        .with_context(|| format!("读取元数据文件失败: {}", path.display()))
                }
            };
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
            if aacid.starts_with("aacid__upload_files_") {
                if !targets.contains(aacid) {
                    continue;
                }
                if let Some(md) = value.get("metadata") {
                    let md5 = json_str(md.get("md5")).map(|s| s.to_ascii_lowercase());
                    let filesize = md.get("filesize").and_then(|v| v.as_u64());
                    let filepath = json_str(md.get("filepath"))
                        .or_else(|| decode_b64_field(md.get("filepath_raw_base64")));
                    index.upload_files.insert(
                        aacid.to_string(),
                        FileMeta {
                            md5,
                            filesize,
                            filepath,
                        },
                    );
                }
            } else if aacid.starts_with("aacid__upload_records_") {
                let Some(md5) = value
                    .pointer("/metadata/md5")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                if !target_md5s.is_empty() && !target_md5s.contains(&md5) {
                    continue;
                }
                if let Some(md) = value.get("metadata") {
                    let rec = parse_record_meta(aacid, md);
                    index.upload_records.insert(md5, rec);
                }
            } else if aacid.starts_with("aacid__duxiu_files_") {
                if let Some(md) = value.get("metadata") {
                    let md5 = json_str(md.get("md5")).map(|s| s.to_ascii_lowercase());
                    let original_md5 =
                        json_str(md.get("original_md5")).map(|s| s.to_ascii_lowercase());
                    let original_pdf_md5 =
                        json_str(md.get("original_pdf_md5")).map(|s| s.to_ascii_lowercase());
                    let keys: Vec<String> = [md5.clone(), original_md5.clone(), original_pdf_md5]
                        .into_iter()
                        .flatten()
                        .filter(|m| target_md5s.contains(m))
                        .collect();
                    if !keys.is_empty() {
                        let meta = DuxiuFileMeta {
                            aacid: aacid.to_string(),
                            filesize: md.get("filesize").and_then(|v| v.as_u64()),
                        };
                        for key in keys {
                            index.duxiu_files.insert(key, meta.clone());
                        }
                    }
                }
            } else if aacid.starts_with("aacid__duxiu_records_") && !duxiu_files.contains(path) {
                duxiu_files.push(path.clone());
                break;
            }
        }
    }

    // Second pass: duxiu_records only for SSIDs referenced by target upload_records.
    let needed: HashSet<String> = index
        .upload_records
        .values()
        .filter_map(|r| r.duxiu_ssid.clone())
        .collect();
    if !needed.is_empty() {
        for path in &duxiu_files {
            let incomplete = path.to_string_lossy().contains(".xltd");
            let reader = open_metadata_reader(path)?;
            let mut lines = reader.lines();
            loop {
                let line = match lines.next() {
                    None => break,
                    Some(Ok(line)) => line,
                    Some(Err(_)) if incomplete => {
                        eprintln!(
                            "[Import] 元数据文件尚未下载完整，读取到截断处结束: {}",
                            path.display()
                        );
                        break;
                    }
                    Some(Err(e)) => {
                        return Err(e)
                            .with_context(|| format!("读取元数据文件失败: {}", path.display()))
                    }
                };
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
                if !aacid.starts_with("aacid__duxiu_records_") {
                    continue;
                }
                let Some(md) = value.get("metadata") else {
                    continue;
                };
                if let Some((ssid, title, author)) = parse_duxiu_record(md) {
                    if needed.contains(&ssid) {
                        index.duxiu_records.insert(
                            ssid,
                            DuxiuMeta {
                                aacid: aacid.to_string(),
                                title,
                                author,
                            },
                        );
                    }
                }
            }
        }
    }

    // Attach duxiu title/author as fallback for upload records.
    let duxiu = &index.duxiu_records;
    for rec in index.upload_records.values_mut() {
        if let Some(ssid) = &rec.duxiu_ssid {
            if let Some(dx) = duxiu.get(ssid) {
                if rec.title.is_none() {
                    rec.title = dx.title.clone();
                }
                if rec.author.is_none() {
                    rec.author = dx.author.clone();
                }
                rec.duxiu_aacid = Some(dx.aacid.clone());
            }
        }
    }
    Ok(index)
}

fn compute_file_md5(path: &Path) -> Result<String> {
    let mut file = File::open(path)?;
    let mut ctx = Md5::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        ctx.update(&buf[..n]);
    }
    let digest = ctx.finalize();
    let mut out = String::with_capacity(32);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    Ok(out)
}

fn decode_text_best(data: &[u8]) -> Option<String> {
    if data.is_empty() {
        return Some(String::new());
    }
    if data.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return std::str::from_utf8(&data[3..]).ok().map(|s| s.to_string());
    }
    if data.starts_with(&[0xFF, 0xFE]) {
        let (text, _, had_errors) = encoding_rs::UTF_16LE.decode(data);
        if !had_errors {
            return Some(text.into_owned());
        }
    }
    if data.starts_with(&[0xFE, 0xFF]) {
        let (text, _, had_errors) = encoding_rs::UTF_16BE.decode(data);
        if !had_errors {
            return Some(text.into_owned());
        }
    }
    if let Ok(text) = std::str::from_utf8(data) {
        return Some(text.to_string());
    }
    let (text, _, had_errors) = encoding_rs::GB18030.decode(data);
    if !had_errors {
        Some(text.into_owned())
    } else {
        None
    }
}

fn looks_like_text(text: &str) -> bool {
    let mut total = 0usize;
    let mut control = 0usize;
    for ch in text.chars().take(8192) {
        if ch == '\0' {
            return false;
        }
        total += 1;
        if ch.is_control() && !matches!(ch, '\n' | '\r' | '\t' | '\x0c') {
            control += 1;
        }
    }
    total == 0 || control * 50 <= total
}

fn line_labeled_value(line: &str, labels: &[&str]) -> Option<String> {
    let sep_pos = line
        .char_indices()
        .find(|(_, c)| matches!(c, ':' | '：' | '='))
        .map(|(i, _)| i)?;
    let key: String = line[..sep_pos]
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    for label in labels {
        let compact: String = label.chars().filter(|c| !c.is_whitespace()).collect();
        if key == compact {
            let value = line[sep_pos..]
                .trim_start_matches(|c: char| matches!(c, ':' | '：' | '=') || c.is_whitespace())
                .trim();
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

fn clean_text_candidate(value: Option<String>) -> Option<String> {
    let text = value?;
    let cleaned = text
        .trim_matches(|c: char| c.is_whitespace() || c == '\0' || c == '"' || c == '\'')
        .trim()
        .to_string();
    if cleaned.is_empty() || cleaned.chars().count() > 200 {
        None
    } else {
        Some(cleaned)
    }
}

fn extract_text_metadata(text: &str) -> (Option<String>, Option<String>) {
    let mut title: Option<String> = None;
    let mut author: Option<String> = None;
    let mut first_plain_line: Option<String> = None;

    for (index, raw) in text.lines().enumerate() {
        if index > 200 {
            break;
        }
        let line = raw.trim().trim_start_matches('\u{feff}');
        if line.is_empty() {
            continue;
        }
        if title.is_none() {
            if let (Some(a), Some(b)) = (line.find('《'), line.find('》')) {
                if b > a + '《'.len_utf8() {
                    let cand = line[a + '《'.len_utf8()..b].trim();
                    if !cand.is_empty() && cand.chars().count() <= 120 {
                        title = Some(cand.to_string());
                    }
                }
            }
            if title.is_none() {
                if let Some(v) = line_labeled_value(
                    line,
                    &[
                        "书名",
                        "标题",
                        "书籍名称",
                        "名称",
                        "作品名",
                        "小说名",
                        "片名",
                        "剧名",
                        "Title",
                    ],
                ) {
                    title = Some(v);
                }
            }
        }
        if author.is_none() {
            if let Some(v) = line_labeled_value(line, &["作者", "Author", "原著"]) {
                author = Some(v);
            }
        }
        if title.is_none() && first_plain_line.is_none() {
            let skip = line.contains("作者")
                || line.contains("http")
                || line.contains("www.")
                || line.contains("下载")
                || line.contains("声明")
                || line.contains("版权")
                || line.contains("简介")
                || line.starts_with('[')
                || line.starts_with("新");
            if !skip && line.chars().count() >= 2 && line.chars().count() <= 60 {
                first_plain_line = Some(line.to_string());
            }
        }
        if title.is_some() && author.is_some() {
            break;
        }
    }
    if title.is_none() {
        title = first_plain_line;
    }
    (title, author)
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn pdf_decode_string(bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() {
        return None;
    }
    if bytes.len() >= 2 && bytes[0] == 0xFE && bytes[1] == 0xFF {
        let (text, _, had_errors) = encoding_rs::UTF_16BE.decode(bytes);
        if !had_errors {
            return Some(text.into_owned());
        }
    }
    if let Ok(text) = std::str::from_utf8(bytes) {
        return Some(text.to_string());
    }
    let (text, _, had_errors) = encoding_rs::GB18030.decode(bytes);
    if !had_errors {
        return Some(text.into_owned());
    }
    Some(bytes.iter().map(|&b| b as char).collect())
}

fn find_pdf_info_string(data: &[u8], key: &[u8]) -> Option<String> {
    let mut pos = 0usize;
    while pos + key.len() < data.len() {
        let offset = find_subslice(&data[pos..], key)?;
        let key_end = pos + offset + key.len();
        pos = key_end;
        let mut i = key_end;
        while i < data.len() && data[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= data.len() {
            continue;
        }
        let candidate = match data[i] {
            b'(' => {
                let mut out = Vec::new();
                let mut depth = 1usize;
                let mut j = i + 1;
                while j < data.len() && depth > 0 {
                    let b = data[j];
                    if b == b'\\' {
                        j += 1;
                        if j >= data.len() {
                            break;
                        }
                        match data[j] {
                            b'n' => out.push(b'\n'),
                            b'r' => out.push(b'\r'),
                            b't' => out.push(b'\t'),
                            b'(' => out.push(b'('),
                            b')' => out.push(b')'),
                            b'\\' => out.push(b'\\'),
                            b'0'..=b'7' => {
                                let mut v = (data[j] - b'0') as u32;
                                let mut consumed = 1usize;
                                while consumed < 3
                                    && j + 1 < data.len()
                                    && (b'0'..=b'7').contains(&data[j + 1])
                                {
                                    j += 1;
                                    v = v * 8 + (data[j] - b'0') as u32;
                                    consumed += 1;
                                }
                                out.push(v as u8);
                            }
                            other => out.push(other),
                        }
                    } else if b == b'(' {
                        depth += 1;
                        out.push(b);
                    } else if b == b')' {
                        depth -= 1;
                        if depth > 0 {
                            out.push(b);
                        }
                    } else {
                        out.push(b);
                    }
                    j += 1;
                }
                pdf_decode_string(&out)
            }
            b'<' if i + 1 < data.len() && data[i + 1] != b'<' => {
                let rel_end = data[i + 1..].iter().position(|&b| b == b'>')?;
                let hexpart = &data[i + 1..i + 1 + rel_end];
                let mut bytes = Vec::new();
                let mut hi: Option<u8> = None;
                for &c in hexpart {
                    if c.is_ascii_whitespace() {
                        continue;
                    }
                    let v = match c {
                        b'0'..=b'9' => c - b'0',
                        b'a'..=b'f' => c - b'a' + 10,
                        b'A'..=b'F' => c - b'A' + 10,
                        _ => continue,
                    };
                    if let Some(h) = hi.take() {
                        bytes.push(h * 16 + v);
                    } else {
                        hi = Some(v);
                    }
                }
                pdf_decode_string(&bytes)
            }
            _ => None,
        };
        if let Some(text) = candidate {
            let cleaned = text.trim_matches('\0').trim().to_string();
            if !cleaned.is_empty()
                && cleaned.chars().count() <= 300
                && !cleaned
                    .chars()
                    .any(|c| c.is_control() && !matches!(c, '\t' | '\n' | '\r'))
            {
                return Some(cleaned);
            }
        }
    }
    None
}

fn decode_xml_entities(text: &str) -> String {
    text.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

fn extract_xmp_value(data: &[u8], tag: &[u8]) -> Option<String> {
    let start = find_subslice(data, tag)? + tag.len();
    let end = (start + 2048).min(data.len());
    let slice = &data[start..end];
    let raw = if let Some(li_pos) = find_subslice(slice, b"<rdf:li") {
        let after_tag = &slice[li_pos + 7..];
        let gt = after_tag.iter().position(|&b| b == b'>')?;
        let content = &after_tag[gt + 1..];
        let lt = content.iter().position(|&b| b == b'<')?;
        String::from_utf8_lossy(&content[..lt]).trim().to_string()
    } else {
        let gt = slice.iter().position(|&b| b == b'>')?;
        let content = &slice[gt + 1..];
        let lt = content.iter().position(|&b| b == b'<')?;
        String::from_utf8_lossy(&content[..lt]).trim().to_string()
    };
    if raw.is_empty() {
        None
    } else {
        Some(decode_xml_entities(&raw))
    }
}

fn is_junk_pdf_metadata(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    text.trim().is_empty() || lower.contains("untitled") || lower.contains("microsoft word")
}

fn extract_pdf_metadata(data: &[u8]) -> (Option<String>, Option<String>) {
    let title = find_pdf_info_string(data, b"/Title")
        .filter(|s| !is_junk_pdf_metadata(s))
        .or_else(|| extract_xmp_value(data, b"<dc:title"))
        .filter(|s| !is_junk_pdf_metadata(s));
    let author = find_pdf_info_string(data, b"/Author")
        .filter(|s| !is_junk_pdf_metadata(s))
        .or_else(|| extract_xmp_value(data, b"<dc:creator"))
        .filter(|s| !is_junk_pdf_metadata(s));
    (clean_text_candidate(title), clean_text_candidate(author))
}

fn extract_embedded_metadata(data: &[u8]) -> (Option<String>, Option<String>) {
    if data.starts_with(b"%PDF") {
        return extract_pdf_metadata(data);
    }
    if let Some(text) = decode_text_best(data) {
        if looks_like_text(&text) {
            let (title, author) = extract_text_metadata(&text);
            return (clean_text_candidate(title), clean_text_candidate(author));
        }
    }
    (None, None)
}

fn path_hint_extension(original_path: Option<&str>) -> Option<String> {
    let ext = Path::new(original_path?)
        .extension()
        .and_then(|e| e.to_str())?
        .trim()
        .trim_start_matches('.')
        .to_ascii_lowercase();
    if !ext.is_empty() && ext.len() <= 8 && ext.bytes().all(|b| b.is_ascii_alphanumeric()) {
        Some(ext)
    } else {
        None
    }
}

/// Detect a book's real format from its bytes. The original path extension is
/// only used as a hint for container/ambiguous formats (e.g. CBZ vs ZIP,
/// MOBI vs AZW3, FB2 inside ZIP), never blindly preferred over content.
pub fn detect_book_format(data: &[u8], original_path: Option<&str>) -> String {
    let hint = path_hint_extension(original_path);
    let hint = hint.as_deref().unwrap_or("");
    if data.is_empty() {
        return if hint.is_empty() {
            "bin".to_string()
        } else {
            hint.to_string()
        };
    }

    // PDF: tolerate a UTF-8 BOM / leading whitespace and a few junk prefix bytes.
    let mut start = 0usize;
    if data.starts_with(&[0xEF, 0xBB, 0xBF]) {
        start = 3;
    }
    while start < data.len() && matches!(data[start], b' ' | b'\t' | b'\r' | b'\n') {
        start += 1;
    }
    if data[start..].starts_with(b"%PDF-")
        || find_subslice(&data[..data.len().min(1024)], b"%PDF-").is_some()
    {
        return "pdf".into();
    }
    if data.starts_with(b"AT&TFORM") && data.len() >= 16 {
        let form = &data[12..16];
        if form == b"DJVU" || form == b"DJVM" || form == b"DJVI" || form == b"THUM" {
            return "djvu".into();
        }
    }
    if data.starts_with(b"ITSF") {
        return "chm".into();
    }
    if data.starts_with(b"ITOLITLS") {
        return "lit".into();
    }
    if data.starts_with(&[0xff, 0xd8, 0xff]) {
        return "jpg".into();
    }
    if data.starts_with(&[0x89, b'P', b'N', b'G']) {
        return "png".into();
    }
    if data.starts_with(b"GIF8") {
        return "gif".into();
    }
    if data.len() >= 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        return "webp".into();
    }
    // Kindle PalmDB (MOBI / AZW / AZW3 / PRC).
    if data.len() >= 68 && &data[60..68] == b"BOOKMOBI" {
        return match hint {
            "azw3" | "azw" | "prc" | "mobi" => hint.to_string(),
            _ => "mobi".to_string(),
        };
    }
    if data.starts_with(b"PK\x03\x04") || data.starts_with(b"PK\x05\x06") {
        let head = &data[..data.len().min(256 * 1024)];
        if find_subslice(head, b"application/epub+zip").is_some()
            || (find_subslice(head, b"META-INF/container.xml").is_some()
                && find_subslice(head, b".opf").is_some())
        {
            return "epub".into();
        }
        if find_subslice(head, b"word/document.xml").is_some() {
            return "docx".into();
        }
        if find_subslice(head, b"xl/workbook.xml").is_some() {
            return "xlsx".into();
        }
        if find_subslice(head, b"ppt/presentation.xml").is_some() {
            return "pptx".into();
        }
        if find_subslice(head, b"FictionBook").is_some() || hint == "fb2" {
            return "fb2".into();
        }
        if hint == "cbz" {
            return "cbz".into();
        }
        if hint == "epub" {
            return "epub".into();
        }
        return "zip".into();
    }
    if data.starts_with(&[0x37, 0x7a, 0xbc, 0xaf, 0x27, 0x1c]) {
        return "7z".into();
    }
    if data.starts_with(b"Rar!") {
        return if hint == "cbr" {
            "cbr".into()
        } else {
            "rar".into()
        };
    }
    if data.starts_with(&[0xd0, 0xcf, 0x11, 0xe0, 0xa1, 0xb1, 0x1a, 0xe1]) {
        if matches!(hint, "doc" | "xls" | "ppt" | "msg" | "msi") {
            return hint.to_string();
        }
        return "cfb".into();
    }
    if data.starts_with(b"{\\rtf") {
        return "rtf".into();
    }
    if data.starts_with(&[0x1f, 0x8b]) {
        return "gz".into();
    }
    if data.starts_with(b"BZh") {
        return "bz2".into();
    }
    if data.starts_with(&[0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00]) {
        return "xz".into();
    }
    if data.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
        return "zst".into();
    }

    if let Some(text) = decode_text_best(data) {
        if looks_like_text(&text) {
            let trimmed = text.trim_start_matches('\u{feff}').trim_start();
            let preview: String = trimmed.chars().take(4096).collect();
            let lower = preview.to_ascii_lowercase();
            if lower.contains("<fictionbook") {
                return "fb2".into();
            }
            if lower.starts_with("<!doctype html")
                || lower.starts_with("<html")
                || lower.starts_with("<head")
                || lower.starts_with("<body")
                || (lower.contains("<html") && lower.contains("</html>"))
            {
                return "html".into();
            }
            if lower.starts_with("<?xml") {
                return match hint {
                    "fb2" => "fb2".into(),
                    "html" | "xhtml" => "html".into(),
                    _ => "xml".into(),
                };
            }
            return match hint {
                "fb2" => "fb2".into(),
                "md" => "md".into(),
                _ => "txt".into(),
            };
        }
    }
    if !hint.is_empty() && hint != "bin" {
        return hint.to_string();
    }
    "bin".into()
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

pub fn run_import(
    manifest_dir: &Path,
    vault: &Vault,
    options: ImportOptions,
) -> Result<ImportReport> {
    run_import_with_progress(manifest_dir, vault, options, |_| {})
}

/// Import while reporting progress snapshots to `on_progress`.
pub fn run_import_with_progress<F>(
    manifest_dir: &Path,
    vault: &Vault,
    options: ImportOptions,
    mut on_progress: F,
) -> Result<ImportReport>
where
    F: FnMut(&ImportProgress),
{
    let files = collect_files(&options.path)?;
    let total_files = files.len();
    let targets: HashSet<String> = files
        .iter()
        .filter_map(|p| p.file_name().and_then(|n| n.to_str()).map(String::from))
        .collect();
    on_progress(&ImportProgress {
        phase: "scan",
        total: total_files,
        ..Default::default()
    });

    // Pre-compute md5 for eligible files (used to join upload_records by md5).
    let mut cache_entries: HashMap<String, (u64, String)> = HashMap::new();
    if let Some(cache_path) = &options.md5_cache {
        if let Ok(text) = fs::read_to_string(cache_path) {
            for line in text.lines() {
                let mut parts = line.splitn(3, '\t');
                let (Some(md5), Some(size), Some(name)) =
                    (parts.next(), parts.next(), parts.next())
                else {
                    continue;
                };
                if md5.len() == 32 && md5.bytes().all(|b| b.is_ascii_hexdigit()) {
                    if let Ok(size) = size.parse::<u64>() {
                        cache_entries.insert(name.trim().to_string(), (size, md5.to_string()));
                    }
                }
            }
            println!(
                "[Import] 已加载 md5 缓存 {} 条: {}",
                cache_entries.len(),
                cache_path.display()
            );
        }
    }
    let mut pre_md5: HashMap<PathBuf, (u64, String)> = HashMap::new();
    let mut target_md5s: HashSet<String> = HashSet::new();
    for (index_file, file) in files.iter().enumerate() {
        if let Some(limit) = options.limit {
            if index_file >= limit {
                break;
            }
        }
        let Ok(meta) = fs::metadata(file) else {
            continue;
        };
        if meta.len() > options.max_file_size {
            continue;
        }
        let name = file
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_string();
        if let Some((size, md5)) = cache_entries.get(&name) {
            if *size == meta.len() {
                target_md5s.insert(md5.clone());
                pre_md5.insert(file.clone(), (meta.len(), md5.clone()));
                on_progress(&ImportProgress {
                    phase: "md5",
                    current: index_file + 1,
                    total: total_files,
                    current_file: Some(name),
                    ..Default::default()
                });
                continue;
            }
        }
        if let Ok(md5) = compute_file_md5(file) {
            cache_entries.insert(name.clone(), (meta.len(), md5.clone()));
            target_md5s.insert(md5.clone());
            pre_md5.insert(file.clone(), (meta.len(), md5));
        }
        on_progress(&ImportProgress {
            phase: "md5",
            current: index_file + 1,
            total: total_files,
            current_file: Some(name),
            ..Default::default()
        });
    }
    if let Some(cache_path) = &options.md5_cache {
        if let Some(parent) = cache_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let mut entries: Vec<(&String, &(u64, String))> = cache_entries.iter().collect();
        entries.sort_by(|a, b| a.0.cmp(b.0));
        let mut text = String::new();
        for (name, (size, md5)) in entries {
            text.push_str(md5);
            text.push('\t');
            text.push_str(&size.to_string());
            text.push('\t');
            text.push_str(name);
            text.push('\n');
        }
        if let Err(e) = write_atomic(cache_path, &text) {
            println!("[Import] 写入 md5 缓存失败: {e}");
        }
    }

    let metadata = if options.metadata.is_empty() {
        MetadataIndex::default()
    } else {
        on_progress(&ImportProgress {
            phase: "metadata",
            total: total_files,
            ..Default::default()
        });
        load_metadata(&options.metadata, &targets, &target_md5s)?
    };
    if !options.metadata.is_empty() {
        println!(
            "已加载元数据: upload_files {} 条, upload_records {} 条(按 md5), duxiu_files {} 个匹配, duxiu_records {} 条; 目标文件 {} 个",
            metadata.upload_files.len(),
            metadata.upload_records.len(),
            metadata
                .duxiu_files
                .values()
                .map(|m| m.aacid.as_str())
                .collect::<HashSet<_>>()
                .len(),
            metadata.duxiu_records.len(),
            targets.len()
        );
    }
    fs::create_dir_all(manifest_dir)?;

    let mut scanned = 0usize;
    let mut imported = 0usize;
    let mut imported_books: Vec<(String, String)> = Vec::new();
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
        on_progress(&ImportProgress {
            phase: "import",
            current: index + 1,
            total: total_files,
            imported,
            failed: errors,
            skipped_existing,
            skipped_large,
            skipped_quota,
            current_file: Some(name.clone()),
        });
        let file_meta = metadata.upload_files.get(&name);

        let file_size = match fs::metadata(file) {
            Ok(m) => m.len(),
            Err(e) => {
                errors += 1;
                println!("[Import][跳过] {name}: 无法读取文件信息: {e}");
                continue;
            }
        };
        if let Some(expected) = file_meta.and_then(|m| m.filesize) {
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
        let md5 = match pre_md5.get(file) {
            Some((_, md5)) => md5.clone(),
            None => match compute_file_md5(file) {
                Ok(md5) => md5,
                Err(e) => {
                    errors += 1;
                    println!("[Import][跳过] {name}: 计算 md5 失败: {e}");
                    continue;
                }
            },
        };
        let record = metadata.upload_records.get(&md5);
        let duxiu_file = metadata.duxiu_files.get(&md5);

        if let Some(expected_md5) = file_meta.and_then(|m| m.md5.as_deref()) {
            if !md5.eq_ignore_ascii_case(expected_md5) {
                errors += 1;
                println!("[Import][跳过] {name}: md5 不匹配（计算 {md5}, 元数据 {expected_md5}）");
                continue;
            }
        }
        let data = match fs::read(file) {
            Ok(data) => data,
            Err(e) => {
                errors += 1;
                println!("[Import][跳过] {name}: 读取失败: {e}");
                continue;
            }
        };
        let book_id = chunk_id_of(&data);
        let manifest_path = manifest_dir.join(format!("{book_id}.json"));
        let (embedded_title, embedded_author) = extract_embedded_metadata(&data);

        let filepath = record
            .and_then(|r| r.filepath.clone())
            .or_else(|| file_meta.and_then(|m| m.filepath.clone()));
        let original_filename = record
            .and_then(|r| r.filepath.as_deref())
            .and_then(basename_of_path)
            .or_else(|| {
                file_meta
                    .and_then(|m| m.filepath.as_deref())
                    .and_then(basename_of_path)
            })
            .or_else(|| {
                if name.starts_with("aacid__") || name.starts_with('.') {
                    None
                } else {
                    Some(name.clone())
                }
            });
        let record_title = record.and_then(|r| r.title.clone()).or(embedded_title);
        let record_author = record.and_then(|r| r.author.clone()).or(embedded_author);
        let duxiu_ssid = record.and_then(|r| r.duxiu_ssid.clone());
        let type_hint = detect_book_format(
            &data,
            filepath
                .as_deref()
                .or(original_filename.as_deref())
                .or(Some(name.as_str())),
        );

        let mut sources: Vec<SourceRef> = Vec::new();
        if file_meta.is_some() || name.starts_with("aacid__upload_files_") {
            sources.push(SourceRef {
                source: SOURCE_UPLOAD_FILES.to_string(),
                aacid: Some(name.clone()),
                filepath: file_meta
                    .and_then(|m| m.filepath.clone())
                    .or_else(|| filepath.clone()),
                md5: Some(md5.clone()),
                filesize: Some(file_size),
            });
        }
        if let Some(rec) = record {
            sources.push(SourceRef {
                source: SOURCE_UPLOAD_RECORDS.to_string(),
                aacid: Some(rec.aacid.clone()),
                filepath: rec.filepath.clone(),
                md5: Some(md5.clone()),
                filesize: Some(file_size),
            });
            if let Some(duxiu_aacid) = &rec.duxiu_aacid {
                sources.push(SourceRef {
                    source: SOURCE_DUXIU_RECORDS.to_string(),
                    aacid: Some(duxiu_aacid.clone()),
                    filepath: None,
                    md5: None,
                    filesize: None,
                });
            }
        }
        if let Some(df) = duxiu_file {
            sources.push(SourceRef {
                source: SOURCE_DUXIU_FILES.to_string(),
                aacid: Some(df.aacid.clone()),
                filepath: None,
                md5: Some(md5.clone()),
                filesize: df.filesize.or(Some(file_size)),
            });
        }

        let meta_title = record_title.clone().or_else(|| {
            original_filename
                .as_deref()
                .or(filepath.as_deref())
                .and_then(|p| Path::new(p).file_stem())
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .map(String::from)
        });

        if manifest_path.exists() {
            // Same content already imported: merge provenance and backfill
            // title/author when the existing values are placeholders.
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
                    if let Some(author) = &record_author {
                        if envelope.metadata.author.is_empty() {
                            envelope.metadata.author = author.clone();
                            changed = true;
                        }
                    }
                    if let Some(ssid) = &duxiu_ssid {
                        if envelope.metadata.duxiu_ssid.is_none() {
                            envelope.metadata.duxiu_ssid = Some(ssid.clone());
                            changed = true;
                        }
                    }
                    if envelope.metadata.format.as_deref() != Some(type_hint.as_str()) {
                        envelope.metadata.format = Some(type_hint.clone());
                        changed = true;
                    }
                    if let Some(original_filename) = &original_filename {
                        if envelope.metadata.original_filename.as_deref()
                            != Some(original_filename.as_str())
                        {
                            envelope.metadata.original_filename = Some(original_filename.clone());
                            changed = true;
                        }
                    }
                    for source in sources {
                        let exists = envelope
                            .metadata
                            .sources
                            .iter()
                            .any(|s| s.source == source.source && s.aacid == source.aacid);
                        if !exists {
                            envelope.metadata.sources.push(source);
                            changed = true;
                        }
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

        let ciphertext_len = file_size.saturating_add(GCM_TAG_LEN as u64);
        let shard_len = canonical_shard_size(file_size) as u64;
        let stripe_size = shard_len * DEFAULT_DATA_SHARDS as u64;
        let stripe_count = ciphertext_len.div_ceil(stripe_size);
        let needed =
            stripe_count * (DEFAULT_DATA_SHARDS + DEFAULT_PARITY_SHARDS) as u64 * shard_len;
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
                md5,
                needed
            );
            continue;
        }

        let encoded = match encode_book_chunks(&data, |chunk| {
            vault
                .put_chunk_deferred(&chunk.id, &chunk.data)
                .map_err(|e| CoreError::ChunkSink(e.to_string()))
        }) {
            Ok(encoded) => encoded,
            Err(e) => {
                errors += 1;
                println!("[Import][跳过] {name}: 编码失败: {e}");
                continue;
            }
        };

        let title = meta_title.unwrap_or_else(|| name.clone());
        let metadata_record = BookMetadata {
            title,
            author: record_author.unwrap_or_default(),
            md5: Some(md5.clone()),
            sha256: Some(encoded.sha256.clone()),
            duxiu_ssid,
            format: Some(type_hint.clone()),
            original_filename,
            sources,
        };
        let envelope = ManifestEnvelope::new(encoded.manifest, metadata_record)?;
        write_atomic(&manifest_path, &envelope.to_json()?)?;
        imported += 1;
        imported_books.push((book_id.clone(), md5.clone()));
        println!(
            "[Import] {name} -> book_id={} manifest_id={} size={} type={type_hint} md5={} chunks={}",
            book_id,
            envelope.manifest_id,
            file_size,
            encoded.md5,
            encoded.chunk_count
        );
    }

    println!();
    vault.flush_meta()?;
    let report = ImportReport {
        scanned,
        imported,
        skipped_existing,
        skipped_large,
        skipped_quota,
        errors,
        imported_books,
    };
    on_progress(&ImportProgress {
        phase: "done",
        current: total_files,
        total: total_files,
        imported,
        failed: errors,
        skipped_existing,
        skipped_large,
        skipped_quota,
        current_file: None,
    });
    println!("导入完成: {}", report.summary());
    println!(
        "Vault: {}/{} 分片，用量 {} / {} 字节",
        vault.chunk_count()?,
        vault.list_chunk_ids()?.len(),
        vault.usage_bytes()?,
        vault.quota_bytes()
    );
    Ok(report)
}

#[cfg(test)]
mod format_tests {
    use super::*;

    #[test]
    fn progress_reports_files_and_final_summary() {
        let base = std::env::temp_dir().join(format!(
            "arcanet-import-progress-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let source = base.join("source");
        let manifests = base.join("manifests");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("a.txt"), b"first tiny book\n").unwrap();
        fs::write(source.join("b.txt"), b"second tiny book\n").unwrap();
        let vault = Vault::open(base.join("vault"), 64 * 1024 * 1024).unwrap();
        let mut progress = Vec::new();
        let report = run_import_with_progress(
            &manifests,
            &vault,
            ImportOptions {
                path: source,
                metadata: Vec::new(),
                max_file_size: u64::MAX,
                limit: None,
                dry_run: false,
                md5_cache: None,
            },
            |p| progress.push(p.clone()),
        )
        .unwrap();
        assert_eq!(report.scanned, 2);
        assert_eq!(report.imported, 2);
        assert_eq!(report.errors, 0);
        assert!(progress.iter().any(|p| p.phase == "md5" && p.total == 2));
        assert!(progress.iter().any(|p| p.phase == "import"));
        let done = progress.iter().rev().find(|p| p.phase == "done").unwrap();
        assert_eq!(done.imported, 2);
        assert_eq!(done.current, 2);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn detects_common_ebook_formats_from_bytes() {
        assert_eq!(detect_book_format(b"%PDF-1.7\n...", None), "pdf");
        assert_eq!(
            detect_book_format(b"AT&TFORM\x00\x00\x10\x00DJVU", Some("x.bin")),
            "djvu"
        );
        let epub = b"PK\x03\x04\x14\x00\x00\x00mimetypeapplication/epub+zip";
        assert_eq!(detect_book_format(epub, Some("aacid__duxiu_files")), "epub");
        let mut mobi = vec![0u8; 68];
        mobi[60..68].copy_from_slice(b"BOOKMOBI");
        assert_eq!(detect_book_format(&mobi, None), "mobi");
        assert_eq!(detect_book_format(&mobi, Some("book.azw3")), "azw3");
        assert_eq!(detect_book_format(b"ITSF\x00\x00\x00\x00", None), "chm");
        assert_eq!(
            detect_book_format(b"<?xml version=\"1.0\"?><FictionBook></FictionBook>", None),
            "fb2"
        );
        assert_eq!(detect_book_format(b"{\\rtf1 hello", Some("a.bin")), "rtf");
        assert_eq!(
            detect_book_format("书名\n作者：某人\n正文...".as_bytes(), Some("a.bin")),
            "txt"
        );
        let cbz = b"PK\x03\x04\x14\x00\x00\x00page1.jpg";
        assert_eq!(detect_book_format(cbz, Some("book.cbz")), "cbz");
        assert_eq!(detect_book_format(cbz, Some("book.zip")), "zip");
    }
}
