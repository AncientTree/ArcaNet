//! Opaque encrypted manifest blobs, stored by lookup key.
//!
//! Unlike the content-addressed [`arcanet_storage::Vault`], a manifest blob's
//! file name is the hash-derived lookup key, so a downloader that only knows
//! the MD5 can request it.  The blob itself is AEAD-encrypted and opaque to
//! storage nodes.

use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{bail, Context, Result};
use arcanet_core::MAX_MANIFEST_BLOB_BYTES;

#[derive(Debug, Clone)]
pub struct ManifestStore {
    dir: PathBuf,
}

impl ManifestStore {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn validate_key(lookup_key: &str) -> Result<()> {
        if lookup_key.len() != 64
            || !lookup_key
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            bail!("非法 Manifest lookup_key: {lookup_key:?}");
        }
        Ok(())
    }

    fn path_for(&self, lookup_key: &str) -> Result<PathBuf> {
        Self::validate_key(lookup_key)?;
        Ok(self.dir.join(lookup_key))
    }

    pub fn put(&self, lookup_key: &str, blob: &[u8]) -> Result<()> {
        if blob.is_empty() || blob.len() > MAX_MANIFEST_BLOB_BYTES {
            bail!(
                "Manifest blob 大小非法: {} 字节（上限 {}）",
                blob.len(),
                MAX_MANIFEST_BLOB_BYTES
            );
        }
        let path = self.path_for(lookup_key)?;
        fs::create_dir_all(&self.dir)
            .with_context(|| format!("创建 manifest blob 目录失败: {}", self.dir.display()))?;
        let tmp = self
            .dir
            .join(format!("{lookup_key}.{}.tmp", std::process::id()));
        fs::write(&tmp, blob)
            .with_context(|| format!("写入 Manifest blob 失败: {}", tmp.display()))?;
        if path.exists() {
            let _ = fs::remove_file(&path);
        }
        fs::rename(&tmp, &path)
            .with_context(|| format!("提交 Manifest blob 失败: {}", path.display()))?;
        Ok(())
    }

    pub fn get(&self, lookup_key: &str) -> Result<Option<Vec<u8>>> {
        let path = self.path_for(lookup_key)?;
        match fs::read(&path) {
            Ok(blob) => Ok(Some(blob)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => {
                Err(e).with_context(|| format!("读取 Manifest blob 失败: {}", path.display()))
            }
        }
    }

    pub fn contains(&self, lookup_key: &str) -> Result<bool> {
        Ok(self.path_for(lookup_key)?.is_file())
    }

    /// All valid lookup keys currently stored locally.
    pub fn lookup_keys(&self) -> Result<Vec<String>> {
        if !self.dir.is_dir() {
            return Ok(Vec::new());
        }
        let mut keys = Vec::new();
        for entry in fs::read_dir(&self.dir)
            .with_context(|| format!("读取 manifest blob 目录失败: {}", self.dir.display()))?
        {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if Self::validate_key(&name).is_ok() {
                keys.push(name);
            }
        }
        keys.sort();
        Ok(keys)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir() -> PathBuf {
        let base = std::env::temp_dir().join(format!(
            "arcanet-manifest-store-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&base).unwrap();
        base
    }

    #[test]
    fn put_get_and_validate_key() {
        let dir = temp_dir();
        let store = ManifestStore::new(dir.clone());
        let key = "a".repeat(64);
        assert_eq!(store.get(&key).unwrap(), None);
        store.put(&key, b"opaque-bytes").unwrap();
        assert!(store.contains(&key).unwrap());
        assert_eq!(store.get(&key).unwrap().unwrap(), b"opaque-bytes");
        assert_eq!(store.lookup_keys().unwrap(), vec![key.clone()]);
        assert!(store.put("short", b"x").is_err());
        assert!(store.put(&key, &[]).is_err());
        assert!(store.get("../etc").is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}
