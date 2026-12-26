//! Local manifest lookup/persistence and output filename/extension resolution.

use anyhow::{Context, Result};
use arcanet_core::{normalize_md5, BookMetadata, CoreManifest, ManifestEnvelope};
use std::{
    fs,
    path::{Path, PathBuf},
};

#[cfg(test)]
use arcanet_core::encode_book;

pub(crate) fn find_local_manifest_by_md5(manifest_dir: &Path, md5: &str) -> Option<ManifestEnvelope> {
    let rd = fs::read_dir(manifest_dir).ok()?;
    for entry in rd.filter_map(|e| e.ok()) {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(json) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(envelope) = ManifestEnvelope::from_json(&json) else {
            continue;
        };
        if let Some(meta_md5) = envelope.metadata.md5.as_deref() {
            if normalize_md5(meta_md5).ok().as_deref() == Some(md5) {
                return Some(envelope);
            }
        }
    }
    None
}

pub(crate) fn write_manifest_file(manifest_dir: &Path, envelope: &ManifestEnvelope) -> Result<()> {
    fs::create_dir_all(manifest_dir)
        .with_context(|| format!("创建 manifest 目录失败: {}", manifest_dir.display()))?;
    let path = manifest_dir.join(format!("{}.json", envelope.core.book_id));
    let json = envelope.to_json()?;
    fs::write(&path, json).with_context(|| format!("写入 manifest 失败: {}", path.display()))?;
    Ok(())
}

const KNOWN_DOWNLOAD_EXTENSIONS: &[&str] = &[
    "pdf", "djvu", "epub", "mobi", "azw3", "azw", "txt", "zip", "rar", "7z", "cbz", "cbr", "cfb",
    "doc", "docx", "rtf", "html", "htm", "xml", "jpg", "jpeg", "png", "gif", "bin",
];

fn plausible_extension(ext: &str) -> Option<String> {
    let ext = ext.trim().trim_start_matches('.').to_ascii_lowercase();
    if !ext.is_empty() && ext.len() <= 8 && ext.bytes().all(|b| b.is_ascii_alphanumeric()) {
        Some(ext)
    } else {
        None
    }
}

fn source_download_extension(metadata: &BookMetadata) -> Option<String> {
    if let Some(format) = &metadata.format {
        if let Some(ext) = plausible_extension(format) {
            if ext != "bin" {
                return Some(ext);
            }
        }
    }
    if let Some(name) = &metadata.original_filename {
        if let Some(ext) = Path::new(name)
            .extension()
            .and_then(|e| e.to_str())
            .and_then(plausible_extension)
        {
            if ext != "bin" {
                return Some(ext);
            }
        }
    }
    for source in &metadata.sources {
        if let Some(filepath) = &source.filepath {
            if let Some(ext) = Path::new(filepath)
                .extension()
                .and_then(|e| e.to_str())
                .and_then(plausible_extension)
            {
                return Some(ext);
            }
        }
    }
    if let Some(ext) = Path::new(metadata.title.trim())
        .extension()
        .and_then(|e| e.to_str())
        .and_then(plausible_extension)
    {
        if KNOWN_DOWNLOAD_EXTENSIONS.contains(&ext.as_str()) {
            return Some(ext);
        }
    }
    None
}

fn looks_like_text_bytes(data: &[u8]) -> bool {
    let sample = &data[..data.len().min(4096)];
    if sample.is_empty() || sample.contains(&0) {
        return false;
    }
    match std::str::from_utf8(sample) {
        Ok(text) => text
            .chars()
            .all(|c| !c.is_control() || matches!(c, '\n' | '\r' | '\t')),
        Err(_) => false,
    }
}

fn sniff_binary_extension(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(b"%PDF") {
        Some("pdf")
    } else if data.starts_with(b"AT&TFORM") {
        Some("djvu")
    } else if data.starts_with(b"PK\x03\x04") {
        let head = &data[..data.len().min(4096)];
        let needle = b"application/epub+zip";
        if head.windows(needle.len()).any(|w| w == needle) {
            Some("epub")
        } else {
            Some("zip")
        }
    } else if data.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("jpg")
    } else if data.starts_with(&[0x89, b'P', b'N', b'G']) {
        Some("png")
    } else if data.starts_with(b"GIF8") {
        Some("gif")
    } else if data.starts_with(&[0xd0, 0xcf, 0x11, 0xe0]) {
        Some("cfb")
    } else if data.starts_with(b"{\\rtf") {
        Some("rtf")
    } else if data.starts_with(b"<html") || data.starts_with(b"<!DOCTYPE") {
        Some("html")
    } else if data.starts_with(b"<?xml") {
        Some("xml")
    } else if data.starts_with(&[0x37, 0x7a, 0xbc, 0xaf, 0x27, 0x1c]) {
        Some("7z")
    } else if data.starts_with(b"Rar!") {
        Some("rar")
    } else if data.starts_with(&[0x1f, 0x8b]) {
        Some("gz")
    } else if data.starts_with(b"BZh") {
        Some("bz2")
    } else if data.starts_with(&[0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00]) {
        Some("xz")
    } else if looks_like_text_bytes(data) {
        Some("txt")
    } else {
        None
    }
}

fn infer_download_extension(data: &[u8], metadata: &BookMetadata) -> String {
    let source_ext = source_download_extension(metadata);
    if let Some(ext) = source_ext.as_deref() {
        if ext != "bin" {
            return ext.to_string();
        }
    }
    if let Some(ext) = sniff_binary_extension(data) {
        return ext.to_string();
    }
    source_ext.unwrap_or_else(|| "bin".to_string())
}

fn sanitize_download_stem(value: &str) -> String {
    let mut out = String::new();
    for (count, c) in value.trim().chars().enumerate() {
        if count >= 120 {
            break;
        }
        let mapped = if c.is_control()
            || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
        {
            '_'
        } else {
            c
        };
        out.push(mapped);
    }
    let trimmed = out
        .trim()
        .trim_matches(|c| c == '.' || c == ' ')
        .to_string();
    if trimmed.is_empty() {
        "download".to_string()
    } else {
        trimmed
    }
}

fn generated_download_name(
    manifest: &CoreManifest,
    metadata: &BookMetadata,
    expected_md5: Option<&str>,
    ext: &str,
) -> String {
    if let Some(original) = metadata.original_filename.as_deref() {
        let sanitized = sanitize_download_stem(original);
        if sanitized != "download" {
            let existing_ext = Path::new(&sanitized)
                .extension()
                .and_then(|e| e.to_str())
                .and_then(plausible_extension);
            return match existing_ext {
                Some(existing) if existing != "bin" => sanitized,
                _ => {
                    let mut path = PathBuf::from(&sanitized);
                    path.set_extension(ext);
                    path.to_string_lossy().into_owned()
                }
            };
        }
    }
    let title = metadata.title.trim();
    let mut stem = if title.is_empty() {
        if let Some(md5) = expected_md5.or(metadata.md5.as_deref()) {
            md5.to_string()
        } else {
            manifest.book_id.chars().take(16).collect()
        }
    } else {
        sanitize_download_stem(title)
    };
    let suffix = format!(".{ext}").to_ascii_lowercase();
    if !stem.to_ascii_lowercase().ends_with(&suffix) {
        stem.push('.');
        stem.push_str(ext);
    }
    stem
}

pub(crate) fn resolve_download_output(
    requested: &Path,
    plaintext: &[u8],
    manifest: &CoreManifest,
    metadata: &BookMetadata,
    expected_md5: Option<&str>,
) -> PathBuf {
    let ext = infer_download_extension(plaintext, metadata);
    let raw = requested.to_string_lossy();
    let is_dir = requested.is_dir() || raw.ends_with('/') || raw.ends_with('\\');
    if is_dir {
        let name = generated_download_name(manifest, metadata, expected_md5, &ext);
        return requested.join(name);
    }
    let mut out = requested.to_path_buf();
    match out.extension().and_then(|e| e.to_str()) {
        None => {
            out.set_extension(&ext);
        }
        Some(existing) if existing.eq_ignore_ascii_case("bin") && ext != "bin" => {
            out.set_extension(&ext);
        }
        _ => {}
    }
    out
}


#[cfg(test)]
mod download_output_tests {
    use super::*;

    #[test]
    fn directory_output_generates_title_and_infers_pdf_extension() {
        let bytes = b"%PDF-1.4\nhello";
        let encoded = encode_book(bytes).unwrap();
        let metadata = BookMetadata {
            title: "资治通鉴（11）".into(),
            ..Default::default()
        };
        let dir = std::env::temp_dir().join(format!("arcanet-dl-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = resolve_download_output(&dir, bytes, &encoded.manifest, &metadata, Some("abcd"));
        assert_eq!(out.parent(), Some(dir.as_path()));
        assert_eq!(
            out.file_name().and_then(|n| n.to_str()),
            Some("资治通鉴（11）.pdf")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn directory_output_prefers_original_filename_over_md5() {
        let bytes = b"first round test";
        let encoded = encode_book(bytes).unwrap();
        let metadata = BookMetadata {
            title: "ignored title".into(),
            format: Some("txt".into()),
            original_filename: Some("第一期第一轮测试-上传-小明.txt".into()),
            ..Default::default()
        };
        let dir = std::env::temp_dir().join(format!("arcanet-dl-name-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = resolve_download_output(
            &dir,
            bytes,
            &encoded.manifest,
            &metadata,
            Some("8884e01d08c5827b0c9f8a6111e27415"),
        );
        assert_eq!(
            out.file_name().and_then(|n| n.to_str()),
            Some("第一期第一轮测试-上传-小明.txt")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn source_filepath_extension_wins_and_epub_is_detected_without_metadata() {
        let bytes = b"PK\x03\x04mimetypeapplication/epub+zip";
        let encoded = encode_book(bytes).unwrap();
        let with_source = BookMetadata {
            title: "Book".into(),
            sources: vec![arcanet_core::SourceRef {
                source: "test".into(),
                aacid: None,
                filepath: Some("dir/book.epub".into()),
                md5: None,
                filesize: None,
            }],
            ..Default::default()
        };
        let out = resolve_download_output(
            Path::new("out/book.bin"),
            bytes,
            &encoded.manifest,
            &with_source,
            None,
        );
        assert_eq!(out, PathBuf::from("out/book.epub"));

        let no_meta = BookMetadata::default();
        let out = resolve_download_output(
            Path::new("out/book"),
            bytes,
            &encoded.manifest,
            &no_meta,
            None,
        );
        assert_eq!(out, PathBuf::from("out/book.epub"));
    }
}
