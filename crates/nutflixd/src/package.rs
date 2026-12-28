//! A packaged video (`nutflix-package` output: `<dir>/nfx.json` and `<dir>/store`) and the
//! open-mode manifest that announces it (NFX-02).
//!
//! [`Package::open`] reads a package an operator named on a terminal. [`inspect`] and
//! [`import`] take one a program named over the control socket (`docs/nfx/control.md` §4.9),
//! into the node's own store, and trust nothing about it.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::Read as _;
use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use nfx_node::NodeError;
use nfx_node::store::{ContentStore, FsStore, is_sha256_name};
use nfx_node::video::rendition_members;
use nfx_proto::hashlist::{self, HashList, Role};
use nfx_proto::manifest::{License, Manifest, Thumb};
use nfx_proto::namespace::VideoAddr;
use rustix::fs::{AtFlags, FileType, Mode, OFlags};
use serde_json::Value;

use crate::{Error, Result};

/// The largest `nfx.json` [`inspect`] reads.
const MAX_META: u64 = 64 * 1024;
/// The largest file of a package [`import`] copies: it is read whole to be hashed.
pub const MAX_IMPORT_FILE: u64 = 256 * 1024 * 1024;
/// The most entries [`inspect`] looks at in a package directory or its store.
const MAX_ENTRIES: usize = 1 << 18;
/// How much of a file [`import`] reads before it looks at its cut-off again.
const CHUNK: u64 = 1 << 20;

/// A verified package.
pub struct Package {
    pub store: FsStore,
    pub root: [u8; 32],
    pub video: VideoAddr,
    pub segs: u64,
    pub list: HashList,
}

/// What `nfx.json` says: the hash list's root, the video's address and its segment count.
fn read_meta(bytes: &[u8]) -> Result<([u8; 32], VideoAddr, u64)> {
    let meta: Value =
        serde_json::from_slice(bytes).map_err(|e| Error::Config(format!("nfx.json: {e}")))?;
    let field = |k: &str| {
        meta.get(k)
            .ok_or_else(|| Error::Config(format!("nfx.json: missing {k}")))
    };
    let root_hex = field("root")?
        .as_str()
        .ok_or_else(|| Error::Config("nfx.json: root".into()))?;
    let mut root = [0u8; 32];
    hex::decode_to_slice(root_hex, &mut root)
        .map_err(|_| Error::Config("nfx.json: root is not 64 hex".into()))?;
    let video = VideoAddr::parse(
        field("video")?
            .as_str()
            .ok_or_else(|| Error::Config("nfx.json: video".into()))?,
    )?;
    let segs = field("segs")?
        .as_u64()
        .ok_or_else(|| Error::Config("nfx.json: segs".into()))?;
    Ok((root, video, segs))
}

impl Package {
    /// Read `<dir>/nfx.json` and verify the hash list in `<dir>/store` against it.
    pub fn open(dir: &Path) -> Result<Self> {
        let (root, video, segs) = read_meta(&std::fs::read(dir.join("nfx.json"))?)?;
        let store = FsStore::open(dir.join("store"))?;
        let list = HashList::verify(&store.get(&hex::encode(root))?, &root, &video, segs)?;
        Ok(Self {
            store,
            root,
            video,
            segs,
            list,
        })
    }

    /// The open-mode, free manifest for this package. `author` and `created_at` are
    /// placeholders: signing sets them.
    pub fn manifest(
        &self,
        title: &str,
        description: &str,
        alt: Option<&str>,
        hashtags: &[String],
        published_at: u64,
    ) -> Result<Manifest> {
        let mut longest_ms = 0u64;
        for r in &self.list.renditions {
            let Some(playlist) = self.list.files.iter().find(|f| f.name == r.playlist) else {
                continue;
            };
            let members = rendition_members(&self.list, &self.store.get(&playlist.sha256)?)?;
            let ms: u64 = self
                .list
                .files
                .iter()
                .filter(|f| members.contains(&f.sha256))
                .filter_map(|f| f.dur_ms)
                .sum();
            longest_ms = longest_ms.max(ms);
        }
        let thumb = self
            .list
            .files
            .iter()
            .filter(|f| f.role == Role::Thumb)
            .find_map(|f| {
                let ext = f.name.rsplit_once('.')?.1;
                let mime = match ext {
                    "jpg" | "jpeg" => "image/jpeg",
                    "png" => "image/png",
                    "webp" => "image/webp",
                    "avif" => "image/avif",
                    _ => return None,
                };
                Some(Thumb {
                    sha256: f.sha256.clone(),
                    mime: mime.into(),
                })
            });
        Ok(Manifest {
            author: String::new(),
            created_at: 0,
            addr: self.video.clone(),
            title: title.to_owned(),
            published_at,
            root: self.root,
            segs: self.segs,
            duration: (longest_ms > 0).then(|| longest_ms.div_ceil(1000)),
            thumb,
            price_hint: Some(0),
            license: License::Open,
            hashtags: hashtags.to_vec(),
            alt: alt.map(str::to_owned),
            description: description.to_owned(),
        })
    }
}

/// Why [`inspect`] refused a package, or [`import`] took nothing.
#[derive(Debug, thiserror::Error)]
pub enum ImportError {
    /// The package is refused: what about it, for stderr. Never a path or a file's content.
    #[error("the package is refused: {0}")]
    Refused(&'static str),
    /// The node's store could not take a file.
    #[error("the store: {0}")]
    Store(NodeError),
    /// Cut off part way: the node is stopping ([`import`]'s `cut`).
    #[error("cut off: the node is stopping")]
    Cut,
}

/// A package [`import`] took into the node's store.
pub struct Imported {
    /// The package, read from the node's store.
    pub package: Package,
    /// The files the store did not hold before: what to take back out when the publish
    /// goes no further. Another fetch may have stored one of them meanwhile, so the caller
    /// takes out only those nothing else it keeps names (`Library::forget_added`).
    pub added: Vec<String>,
}

/// Why [`import`] went no further, and what it had copied into the store by then (the files
/// the store did not hold before), which it leaves there: the caller decides what to take
/// out again, as for [`Imported::added`].
#[derive(Debug)]
pub struct ImportFailed {
    pub error: ImportError,
    pub added: Vec<String>,
}

/// A package [`inspect`] checked, its store directory held open, not yet copied:
/// [`import`] copies it.
pub struct Inspected {
    /// The package's `store` directory: the one checked is the one copied from.
    files: OwnedFd,
    /// The node's user.
    own: u32,
    root: [u8; 32],
    video: VideoAddr,
    segs: u64,
    list: HashList,
    list_bytes: Vec<u8>,
}

impl Inspected {
    /// The video's `<namespace>:<video-id>`, as its hash list names it.
    #[must_use]
    pub fn video(&self) -> &VideoAddr {
        &self.video
    }

    /// The files the video is made of, by sha256: its hash list and every file it names.
    #[must_use]
    pub fn files(&self) -> BTreeSet<String> {
        self.list
            .files
            .iter()
            .map(|f| f.sha256.clone())
            .chain([hex::encode(self.root)])
            .collect()
    }
}

/// Check the package at `dir`, as `publish` over the control socket does
/// (`docs/nfx/control.md` §4.9), and hold it open for [`import`]. Refused: a path that is
/// not absolute; a directory, or its `store` directory, reached through a symlink at its last
/// component, not this user's, or writable by group or others; in either, any entry that is a
/// symlink, is neither a regular file nor a directory, or is not this user's; an `nfx.json`
/// or a hash list that is not valid; and a hash list that names a file over
/// [`MAX_IMPORT_FILE`]. Nothing is copied. Blocking: run it off the runtime.
pub fn inspect(dir: &Path) -> core::result::Result<Inspected, ImportError> {
    use ImportError::Refused;
    if !dir.is_absolute() {
        return Err(Refused("not an absolute path"));
    }
    // Named by its last component, whatever the path's spelling: NOFOLLOW alone would follow
    // a symlink written as `link/` or `link/.`.
    let dir: PathBuf = dir.components().collect();
    let own = rustix::process::geteuid().as_raw();
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let pkg = rustix::fs::openat(rustix::fs::CWD, &dir, flags, Mode::empty())
        .map_err(|_| Refused("not a directory that can be opened (a symlink is refused)"))?;
    let st = rustix::fs::fstat(&pkg).map_err(|_| Refused("cannot be read"))?;
    if st.st_uid != own {
        return Err(Refused("belongs to another user"));
    }
    if st.st_mode & 0o022 != 0 {
        return Err(Refused("is writable by group or others"));
    }
    entries_are_plain(&pkg, own)?;
    let (root, video, segs) = read_meta(&read_in(&pkg, "nfx.json", MAX_META, own, None)?)
        .map_err(|_| Refused("nfx.json is not a package's"))?;
    let files = rustix::fs::openat(&pkg, "store", flags, Mode::empty())
        .map_err(|_| Refused("has no store directory"))?;
    // As the package directory: whoever may write in it may put a file there between this
    // look and the copy.
    let st = rustix::fs::fstat(&files).map_err(|_| Refused("cannot be read"))?;
    if st.st_uid != own {
        return Err(Refused("has a store directory of another user"));
    }
    if st.st_mode & 0o022 != 0 {
        return Err(Refused("has a store directory writable by group or others"));
    }
    entries_are_plain(&files, own)?;
    let list_bytes = read_in(
        &files,
        &hex::encode(root),
        hashlist::MAX_BYTES as u64,
        own,
        None,
    )?;
    let list = HashList::verify(&list_bytes, &root, &video, segs)
        .map_err(|_| Refused("its hash list is not valid"))?;
    if list.files.iter().any(|f| f.size > MAX_IMPORT_FILE) {
        return Err(Refused("a file is too large to publish over the socket"));
    }
    Ok(Inspected {
        files,
        own,
        root,
        video,
        segs,
        list,
        list_bytes,
    })
}

/// Copy the package [`inspect`] checked into `store`. Refused: a file not of the size the
/// hash list declares, and any file that does not hash to its name. Every file is opened by
/// name in the directory held, following no symlink, and hashed as it is copied, so what is
/// kept is what the hash list names whatever the package directory holds. Blocking: run it
/// off the runtime.
///
/// `cut` is looked at before each file, and between each [`CHUNK`] of one: once it is set
/// (the node stops), the copy ends there with [`ImportError::Cut`]. However it fails, what it
/// copied stays in the store, and [`ImportFailed::added`] names it.
pub fn import(
    package: Inspected,
    store: &FsStore,
    cut: &AtomicBool,
) -> core::result::Result<Imported, ImportFailed> {
    use ImportError::Refused;
    let Inspected {
        files,
        own,
        root,
        video,
        segs,
        list,
        list_bytes,
    } = package;
    let mut added = Vec::new();
    let copied = (|| {
        if cut.load(Ordering::Relaxed) {
            return Err(ImportError::Cut);
        }
        put(store, &hex::encode(root), &list_bytes, &mut added)?;
        let mut seen = BTreeSet::new();
        for f in &list.files {
            if !seen.insert(f.sha256.as_str()) {
                continue;
            }
            if cut.load(Ordering::Relaxed) {
                return Err(ImportError::Cut);
            }
            let bytes = read_in(&files, &f.sha256, f.size, own, Some(cut))?;
            if bytes.len() as u64 != f.size {
                return Err(Refused("a file is not the size its hash list declares"));
            }
            put(store, &f.sha256, &bytes, &mut added)?;
        }
        Ok(())
    })();
    if let Err(error) = copied {
        return Err(ImportFailed { error, added });
    }
    Ok(Imported {
        package: Package {
            store: store.clone(),
            root,
            video,
            segs,
            list,
        },
        added,
    })
}

/// Store `bytes` as `sha`, only if they hash to it; note it in `added` when it is new.
fn put(
    store: &FsStore,
    sha: &str,
    bytes: &[u8],
    added: &mut Vec<String>,
) -> core::result::Result<(), ImportError> {
    let had = store.has(sha);
    store.put_verified(sha, bytes).map_err(|e| match e {
        NodeError::Poisoned { .. } => ImportError::Refused("a file is not what its hash list says"),
        e => ImportError::Store(e),
    })?;
    if !had {
        added.push(sha.to_owned());
    }
    Ok(())
}

/// Whether every entry of the directory `dir` is a regular file or a directory of the user
/// `own`, none a symlink. Refused at [`MAX_ENTRIES`] entries.
fn entries_are_plain(dir: &OwnedFd, own: u32) -> core::result::Result<(), ImportError> {
    use ImportError::Refused;
    let list = rustix::fs::Dir::read_from(dir).map_err(|_| Refused("cannot be listed"))?;
    for (n, entry) in list.enumerate() {
        if n > MAX_ENTRIES {
            return Err(Refused("holds too many entries"));
        }
        let entry = entry.map_err(|_| Refused("cannot be listed"))?;
        let name = entry.file_name();
        if name.to_bytes() == b"." || name.to_bytes() == b".." {
            continue;
        }
        let st = rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|_| Refused("an entry cannot be read"))?;
        let kind = FileType::from_raw_mode(st.st_mode);
        if kind.is_symlink() {
            return Err(Refused("holds a symlink"));
        }
        if !kind.is_file() && !kind.is_dir() {
            return Err(Refused(
                "holds an entry that is neither a file nor a directory",
            ));
        }
        if st.st_uid != own {
            return Err(Refused("holds an entry of another user"));
        }
    }
    Ok(())
}

/// The file `name` in the directory `dir`, read whole: opened following no symlink, a regular
/// file of the user `own`, of at most `max` bytes. `name` is one this module chose, or a
/// sha256 in hex. With `cut`, read a [`CHUNK`] at a time, and given up with
/// [`ImportError::Cut`] once it is set.
fn read_in(
    dir: &OwnedFd,
    name: &str,
    max: u64,
    own: u32,
    cut: Option<&AtomicBool>,
) -> core::result::Result<Vec<u8>, ImportError> {
    use ImportError::Refused;
    if name != "nfx.json" && !is_sha256_name(name) {
        return Err(Refused("names a file that is not a sha256"));
    }
    // NONBLOCK: a FIFO at the name opens at once instead of waiting, and is refused below.
    let fd = rustix::fs::openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|_| Refused("a file it names is missing or cannot be opened"))?;
    let file = File::from(fd);
    let meta = file
        .metadata()
        .map_err(|_| Refused("a file cannot be read"))?;
    if !meta.is_file() || meta.uid() != own {
        return Err(Refused("a file is not a regular file of the node's user"));
    }
    if meta.len() > max {
        return Err(Refused("a file is larger than it may be"));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    let mut file = file.take(max.saturating_add(1));
    loop {
        if cut.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(ImportError::Cut);
        }
        let read = file
            .by_ref()
            .take(CHUNK)
            .read_to_end(&mut bytes)
            .map_err(|_| Refused("a file cannot be read"))?;
        if read == 0 {
            break;
        }
    }
    if bytes.len() as u64 > max {
        return Err(Refused("a file is larger than it may be"));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::os::unix::fs::PermissionsExt as _;
    use std::path::PathBuf;

    use base64::Engine as _;

    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("nutflixd-package-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn chmod(path: &Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    /// The test-vector video as a package at `dir`, its directories 0755 whatever the umask.
    fn vector_package(dir: &Path) {
        let m: Value =
            serde_json::from_str(include_str!("../../../spec/test-vectors/manifest.json")).unwrap();
        let event: nfx_proto::event::Event = serde_json::from_value(m["event"].clone()).unwrap();
        let manifest = Manifest::from_event(&event).unwrap();
        let hl: Value =
            serde_json::from_str(include_str!("../../../spec/test-vectors/hashlist.json")).unwrap();
        let list: HashList = serde_json::from_value(hl["hashlist"].clone()).unwrap();
        let store = FsStore::open(dir.join("store")).unwrap();
        store.put(&list.render()).unwrap();
        for b64 in hl["fabricated"].as_object().unwrap().values() {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(b64.as_str().unwrap())
                .unwrap();
            store.put(&bytes).unwrap();
        }
        for text in hl["playlists"].as_object().unwrap().values() {
            store.put(text.as_str().unwrap().as_bytes()).unwrap();
        }
        let meta = serde_json::json!({
            "root": manifest.root_hex(),
            "video": manifest.addr.to_string(),
            "segs": manifest.segs,
        });
        std::fs::write(dir.join("nfx.json"), meta.to_string()).unwrap();
        chmod(dir, 0o755);
        chmod(&dir.join("store"), 0o755);
    }

    /// A package whose `store` directory others may write in is refused, as the package
    /// directory is; a copy cut off before it began takes nothing, and one let run takes all.
    #[test]
    fn a_store_open_to_others_is_refused_and_a_cut_copy_takes_nothing() {
        let dir = scratch("inspect");
        let pkg = dir.join("package");
        std::fs::create_dir_all(&pkg).unwrap();
        vector_package(&pkg);
        for mode in [0o775, 0o757] {
            chmod(&pkg.join("store"), mode);
            let Err(ImportError::Refused(why)) = inspect(&pkg) else {
                panic!("taken with its store {mode:o}");
            };
            assert!(why.contains("store directory"), "{why}");
        }
        chmod(&pkg.join("store"), 0o755);

        let Ok(inspected) = inspect(&pkg) else {
            panic!("refused");
        };
        let cut = FsStore::open(dir.join("cut")).unwrap();
        let Err(failed) = import(inspected, &cut, &AtomicBool::new(true)) else {
            panic!("not cut off");
        };
        assert!(matches!(failed.error, ImportError::Cut));
        assert!(failed.added.is_empty());

        let Ok(inspected) = inspect(&pkg) else {
            panic!("refused");
        };
        let files = inspected.files();
        let whole = FsStore::open(dir.join("whole")).unwrap();
        let Ok(imported) = import(inspected, &whole, &AtomicBool::new(false)) else {
            panic!("not taken");
        };
        assert_eq!(imported.added.len(), files.len());
        assert!(files.iter().all(|f| whole.has(f)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A file is read a [`CHUNK`] at a time, whole, and no further than its bound; once the
    /// cut-off is set, not at all.
    #[test]
    fn a_file_is_read_a_chunk_at_a_time_until_it_is_cut_off() {
        let dir = scratch("chunks");
        let bytes: Vec<u8> = (0..CHUNK * 2 + 12_345).map(|i| (i % 251) as u8).collect();
        let name = "ab".repeat(32);
        std::fs::write(dir.join(&name), &bytes).unwrap();
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let fd = rustix::fs::openat(rustix::fs::CWD, &dir, flags, Mode::empty()).unwrap();
        let own = rustix::process::geteuid().as_raw();
        let len = bytes.len() as u64;
        let go = AtomicBool::new(false);
        let Ok(read) = read_in(&fd, &name, len, own, Some(&go)) else {
            panic!("not read");
        };
        assert_eq!(read, bytes);
        assert!(matches!(
            read_in(&fd, &name, len - 1, own, Some(&go)),
            Err(ImportError::Refused(_))
        ));
        let stop = AtomicBool::new(true);
        assert!(matches!(
            read_in(&fd, &name, len, own, Some(&stop)),
            Err(ImportError::Cut)
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
