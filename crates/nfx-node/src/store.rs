//! The NFX content store: a directory of files named by their lowercase-hex sha256.
//!
//! Content-addressed files never change, so the store is append-only and a file's name
//! is its integrity check. The Blossom rule is enforced by the trait itself: an
//! implementation supplies only raw reads and writes, and the provided [`ContentStore::get`]
//! and [`ContentStore::put_verified`] hash every byte on the way in and on the way out.
//! A new backend cannot forget to verify.

use std::fs::{self, File, OpenOptions};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use nfx_proto::hashlist::verify_file;
use nfx_proto::sha256;

use crate::written::Written;
use crate::{NodeError, Result};

/// Whether `s` can name a file: 64 lowercase hex.
#[must_use]
pub fn is_sha256_name(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A content-addressed store. Swappable (spike S1): iroh-blobs is transport, not storage.
///
/// Implement the `raw_*` methods and `remove`, and [`ContentStore::removals`] when `remove` can
/// drop a file; call the provided ones. [`ContentStore::get`], [`ContentStore::put_verified`]
/// and [`ContentStore::put`] are the verification boundary and must not be overridden.
pub trait ContentStore: Send + Sync {
    /// Whether a file named `sha256` is present (not whether it is intact).
    fn has(&self, sha256: &str) -> bool;
    /// The stored bytes, unchecked. `sha256` has already been validated as a name.
    fn raw_read(&self, sha256: &str) -> Result<Vec<u8>>;
    /// The first `len` of the stored bytes, unchecked; all of them when there are fewer.
    fn raw_begin(&self, sha256: &str, len: usize) -> Result<Vec<u8>> {
        let mut bytes = self.raw_read(sha256)?;
        bytes.truncate(len);
        Ok(bytes)
    }
    /// Store bytes under `sha256` atomically. The bytes have already been verified.
    fn raw_write(&self, sha256: &str, bytes: &[u8]) -> Result<()>;
    /// Remove a file (used to drop one that no longer verifies). Absent is not an error.
    fn remove(&self, sha256: &str) -> Result<()>;
    /// A filesystem path for the file, when the store has one (for import by reference).
    fn path_of(&self, sha256: &str) -> Option<PathBuf>;
    /// A number that changes whenever [`ContentStore::remove`] has dropped a file (how many it
    /// has, since the store was opened), so that what a cache counted as held is looked for
    /// again. 0 for a store that never drops one; a cache still looks again now and then
    /// (a file can go behind the store's back).
    fn removals(&self) -> u64 {
        0
    }

    /// Read a file and check it against its name before returning it.
    fn get(&self, sha256: &str) -> Result<Vec<u8>> {
        if !is_sha256_name(sha256) {
            return Err(NodeError::Collection(format!("not a sha256: {sha256:?}")));
        }
        let bytes = self.raw_read(sha256)?;
        verify_file(sha256, &bytes)?;
        Ok(bytes)
    }

    /// Store bytes only if they hash to `expected`.
    fn put_verified(&self, expected: &str, bytes: &[u8]) -> Result<()> {
        if !is_sha256_name(expected) {
            return Err(NodeError::Collection(format!("not a sha256: {expected:?}")));
        }
        let got = hex::encode(sha256(bytes));
        if got != expected {
            return Err(NodeError::Poisoned {
                what: "store ingest".into(),
                expected: expected.into(),
                got,
            });
        }
        if self.has(expected) && self.get(expected).is_ok() {
            return Ok(());
        }
        self.raw_write(expected, bytes)
    }

    /// Store bytes under their own sha256; returns it.
    fn put(&self, bytes: &[u8]) -> Result<String> {
        let sha = hex::encode(sha256(bytes));
        self.put_verified(&sha, bytes)?;
        Ok(sha)
    }
}

/// The store layout `nutflix-package` writes: `<dir>/<sha256>`.
#[derive(Debug, Clone)]
pub struct FsStore {
    dir: PathBuf,
    /// Files dropped by [`ContentStore::remove`], shared by every clone.
    removed: Arc<AtomicU64>,
    /// Where each file this store puts in the directory is noted ([`FsStore::recording`]).
    written: Option<Arc<Written>>,
}

impl FsStore {
    pub fn open(dir: impl AsRef<Path>) -> Result<Self> {
        fs::create_dir_all(dir.as_ref())?;
        Ok(Self {
            dir: dir.as_ref().canonicalize()?,
            removed: Arc::new(AtomicU64::new(0)),
            written: None,
        })
    }

    /// Note each file this store, and every clone of it, puts in the directory in `written`,
    /// so that they are told from those another program put there ([`FsStore::wrote`]).
    #[must_use]
    pub fn recording(mut self, written: Arc<Written>) -> Self {
        self.written = Some(written);
        self
    }

    /// Where what this store puts in the directory is noted, if anywhere.
    #[must_use]
    pub fn written(&self) -> Option<&Arc<Written>> {
        self.written.as_ref()
    }

    /// Whether the file `sha256` is here and is one that the list this store notes its files in
    /// names ([`Written`]). Never, for a store that notes none.
    #[must_use]
    pub fn wrote(&self, sha256: &str) -> bool {
        let (Some(written), Some(path)) = (&self.written, self.file(sha256)) else {
            return false;
        };
        fs::symlink_metadata(path).is_ok_and(|there| written.is_ours(sha256, &there))
    }

    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn file(&self, sha256: &str) -> Option<PathBuf> {
        is_sha256_name(sha256).then(|| self.dir.join(sha256))
    }
}

/// Distinguishes temp files written concurrently by one process.
static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

impl ContentStore for FsStore {
    fn has(&self, sha256: &str) -> bool {
        self.file(sha256).is_some_and(|p| p.is_file())
    }

    fn raw_read(&self, sha256: &str) -> Result<Vec<u8>> {
        let path = self
            .file(sha256)
            .ok_or_else(|| NodeError::Collection(format!("not a sha256: {sha256:?}")))?;
        Ok(fs::read(path)?)
    }

    fn raw_begin(&self, sha256: &str, len: usize) -> Result<Vec<u8>> {
        let path = self
            .file(sha256)
            .ok_or_else(|| NodeError::Collection(format!("not a sha256: {sha256:?}")))?;
        let mut bytes = Vec::new();
        File::open(path)?.take(len as u64).read_to_end(&mut bytes)?;
        Ok(bytes)
    }

    /// A fresh temp file per write (created exclusively, never shared between writers),
    /// synced, then renamed over the final name: readers see the old file or the whole
    /// new one, and concurrent writers of one sha256 cannot truncate each other. One that is
    /// new there is noted as this program's, when it keeps a list ([`FsStore::recording`]).
    fn raw_write(&self, sha256: &str, bytes: &[u8]) -> Result<()> {
        let path = self
            .file(sha256)
            .ok_or_else(|| NodeError::Collection(format!("not a sha256: {sha256:?}")))?;
        let tmp = self.dir.join(format!(
            ".tmp-{sha256}-{}-{}",
            std::process::id(),
            TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let written = (|| {
            let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
            file.write_all(bytes)?;
            file.sync_all()?;
            match &self.written {
                Some(written) => {
                    drop(file);
                    written.place(sha256, &tmp, &path)?;
                }
                None => fs::rename(&tmp, &path)?,
            }
            File::open(&self.dir)?.sync_all()
        })();
        if written.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        Ok(written?)
    }

    fn remove(&self, sha256: &str) -> Result<()> {
        let Some(path) = self.file(sha256) else {
            return Ok(());
        };
        if let Some(written) = &self.written {
            written.dropping(sha256, &path);
        }
        match fs::remove_file(path) {
            Ok(()) => {
                self.removed.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            Err(_) => Ok(()),
        }
    }

    fn path_of(&self, sha256: &str) -> Option<PathBuf> {
        self.file(sha256).filter(|p| p.is_file())
    }

    fn removals(&self) -> u64 {
        self.removed.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn concurrent_writers_of_one_file_never_leave_a_bad_copy() {
        let dir = std::env::temp_dir().join(format!("nfx-store-race-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store = Arc::new(FsStore::open(&dir).unwrap());
        let bytes: Arc<Vec<u8>> = Arc::new((0..1_000_000u32).map(|i| i as u8).collect());
        let sha = hex::encode(sha256(&bytes));
        let writers: Vec<_> = (0..8)
            .map(|_| {
                let (store, bytes, sha) = (store.clone(), bytes.clone(), sha.clone());
                std::thread::spawn(move || {
                    for _ in 0..10 {
                        store.raw_write(&sha, &bytes).unwrap();
                        store.get(&sha).unwrap();
                    }
                })
            })
            .collect();
        for w in writers {
            w.join().unwrap();
        }
        assert_eq!(store.get(&sha).unwrap(), *bytes);
        let leftovers = fs::read_dir(&dir).unwrap().count();
        assert_eq!(leftovers, 1, "no temp files left behind");
        assert_eq!(store.removals(), 0);
        store.remove(&sha).unwrap();
        store.remove(&sha).unwrap();
        assert!(!store.has(&sha));
        assert_eq!(
            store.removals(),
            1,
            "counted once: the second found nothing"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn names_and_contents_are_checked_by_the_trait() {
        let dir = std::env::temp_dir().join(format!("nfx-store-names-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store = FsStore::open(&dir).unwrap();
        assert!(store.get("../etc/passwd").is_err());
        assert!(store.put_verified(&"0".repeat(64), b"x").is_err());
        let sha = store.put(b"hello").unwrap();
        assert_eq!(store.raw_begin(&sha, 4).unwrap(), b"hell");
        assert_eq!(store.raw_begin(&sha, 99).unwrap(), b"hello");
        assert!(store.raw_begin("../etc/passwd", 4).is_err());
        fs::write(dir.join(&sha), b"jello").unwrap();
        assert!(store.get(&sha).is_err(), "a rotted file fails verification");
        let _ = fs::remove_dir_all(&dir);
    }
}
