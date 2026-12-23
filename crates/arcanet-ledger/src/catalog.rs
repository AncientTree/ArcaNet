//! Trusted external book catalog snapshot (MD5 set / Merkle-style root).

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogSnapshot {
    pub version: u64,
    md5s: BTreeSet<String>,
    pub root: String,
}

impl CatalogSnapshot {
    /// Build a normalized snapshot from an external trusted MD5 list.
    pub fn from_md5s<I, S>(version: u64, md5s: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let set: BTreeSet<String> = md5s
            .into_iter()
            .map(|s| s.as_ref().trim().to_ascii_lowercase())
            .filter(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            .collect();
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"arcanet/catalog-md5/v1");
        for md5 in &set {
            hasher.update(md5.as_bytes());
            hasher.update(b"\n");
        }
        let root = hasher.finalize().to_hex().to_string();
        Self {
            version,
            md5s: set,
            root,
        }
    }

    pub fn contains_md5(&self, md5: &str) -> bool {
        self.md5s.contains(&md5.trim().to_ascii_lowercase())
    }

    pub fn len(&self) -> usize {
        self.md5s.len()
    }

    pub fn is_empty(&self) -> bool {
        self.md5s.is_empty()
    }
}
