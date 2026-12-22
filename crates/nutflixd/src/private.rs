//! A directory no other user can enter, or one that a single group may only pass through:
//! where the node keeps what no other user of the machine may reach (its creator keys, its
//! control socket).

use std::fs::{File, Metadata, Permissions};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use rustix::fs::{Mode, OFlags};

use crate::{Error, Result};

/// Make sure `dir` is a directory this user owns that no other user may enter, creating it
/// (mode 0700) if it is not there (its parent must exist). `what` names it in a refusal
/// ("key directory").
///
/// With `group` (a gid), the members of that group may pass through it to a name they
/// already know, and nothing more: the directory is made mode 0710 in that group, and a
/// directory that is not yet in it but grants its own group nothing is moved into it. This
/// user must be in the group (or be root).
///
/// Refused, with or without `group`: a symlink (it is not followed, however the path
/// spells it), anything that is not a directory, another user's directory, and a path that
/// does not end in the directory's own name (`/`, `..`). `.` alone is the working directory,
/// checked like any other. Without `group`: a directory open to group or others. With it:
/// one open to others, writable by its group, or open to a group other than `group`; one
/// in a group this user could not put it back in, were a start to fail part way; one with
/// an access ACL beyond its mode bits (0710 would open its mask to the entries it names);
/// one with a default ACL (what is made in it would take that ACL's entries in place of the
/// modes the node sets: its group entry may let the group in to nothing, and its named
/// entries let others in); and a `group` of -1, which `chown` reads as "no change".
///
/// The directory is returned open, as it was checked: work relative to it, and a directory
/// put at the same path afterwards is never used.
pub fn dir(dir: &Path, what: &str, group: Option<u32>) -> Result<OwnedFd> {
    let private = open(dir, what, group)?;
    private.grant()?;
    Ok(private.into())
}

/// [`dir`] in two steps: this one creates the directory if it is not there, opens it and
/// checks it, and changes nothing of one that is there. [`Private::grant`] then gives it to
/// the group. A caller that serializes the users of a directory (the control socket's lock)
/// takes its lock in between, and does all its own work in the directory before it grants
/// it, so a start that is refused, or stopped part way, leaves the directory as it was.
pub fn open(dir: &Path, what: &str, group: Option<u32>) -> Result<Private> {
    open_at(rustix::fs::CWD, dir, what, group)
}

/// [`open`], with a relative `dir` read from `base` where [`open`] reads it from the working
/// directory.
fn open_at(base: impl AsFd, dir: &Path, what: &str, group: Option<u32>) -> Result<Private> {
    let refuse = |why: &str| Error::Config(format!("{}: {what} {why}", dir.display()));
    // NOFOLLOW: a symlink at `dir` is refused, not followed. DIRECTORY: so is anything
    // else that is not a directory. The checks read the directory opened.
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = if dir.as_os_str() == "." {
        // The working directory itself: it is there, and no name is looked up, so there is
        // nothing to make and no symlink to follow.
        rustix::fs::openat(&base, ".", flags, Mode::empty()).map_err(io)?
    } else {
        // The directory is named by its last component in the directory above it, whatever
        // the path's spelling: `link/.` and `link/` are `link` in its parent, so a symlink
        // is refused for each. The parent's own path may lead through symlinks; it is not
        // checked.
        let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) else {
            return Err(refuse("must be named by a path that ends in its own name"));
        };
        let parent = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        // PATH: the parent is only looked in, so it need not be readable.
        let parent = rustix::fs::openat(
            &base,
            parent,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(io)?;
        match rustix::fs::mkdirat(&parent, name, Mode::from_raw_mode(0o700)) {
            Ok(()) | Err(rustix::io::Errno::EXIST) => {}
            Err(e) => return Err(io(e)),
        }
        rustix::fs::openat(&parent, name, flags, Mode::empty()).map_err(|e| {
            if e == rustix::io::Errno::LOOP || e == rustix::io::Errno::NOTDIR {
                refuse("is not a directory (a symlink is refused)")
            } else {
                io(e)
            }
        })?
    };
    let private = Private {
        file: File::from(fd),
        path: dir.to_path_buf(),
        what: what.to_owned(),
        group,
    };
    private.check()?;
    Ok(private)
}

/// Open the lock file `name` in the directory `dir`, made if it is not there; a symlink is
/// refused. The caller checks that it is a regular file, locks it, and then sets its mode
/// ([`own_alone`]).
///
/// Opened for writing: an exclusive flock on NFS is a write lock of its bytes, refused
/// (`EBADF`) on a file open for reading only. For reading where writing is refused, which a
/// local flock takes as well: a lock file left 0400 by a start killed before it set the mode
/// (under a umask that takes the owner's write, 0200) still opens, and is set right this
/// time; so does one on a file system mounted read-only. One left 0200 (a umask that takes
/// the owner's read) opens for writing. NONBLOCK: a FIFO here opens at once instead of
/// waiting, for reading (for writing it has no reader, `ENXIO`), and the caller refuses it. It
/// has no effect on a regular file or its lock. Nothing is ever written to it.
pub(crate) fn open_lock(dir: impl AsFd, name: &str) -> rustix::io::Result<File> {
    let open = |access: OFlags| {
        rustix::fs::openat(
            &dir,
            name,
            access | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
    };
    use rustix::io::Errno;
    match open(OFlags::WRONLY) {
        Err(Errno::ACCESS | Errno::ROFS | Errno::NXIO) => open(OFlags::RDONLY),
        opened => opened,
    }
    .map(File::from)
}

/// Set the lock file `lock` to 0600: made under a umask that takes the owner's read or write,
/// it is 0200 or 0400. Called by the one that holds the lock, so that one refused changes
/// nothing.
pub(crate) fn own_alone(lock: &File) -> rustix::io::Result<()> {
    if rustix::fs::fstat(lock)?.st_mode & 0o7777 != 0o600 {
        rustix::fs::fchmod(lock, Mode::from_raw_mode(0o600))?;
    }
    Ok(())
}

/// A directory that [`open`] checked and holds open. With a group named, it is given to
/// that group only by [`Private::grant`].
#[derive(Debug)]
pub struct Private {
    file: File,
    /// For messages only.
    path: PathBuf,
    what: String,
    group: Option<u32>,
}

impl AsFd for Private {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.file.as_fd()
    }
}

impl From<Private> for OwnedFd {
    fn from(private: Private) -> Self {
        private.file.into()
    }
}

impl Private {
    /// Check the directory again, as it is now, and with a group named, move it into that
    /// group and make it 0710. If the mode cannot be set once the group has moved, the
    /// group is put back; if that fails too, the error says so.
    pub fn grant(&self) -> Result<()> {
        let meta = self.check()?;
        let Some(gid) = self.group else {
            return Ok(());
        };
        if meta.gid() != gid {
            // Its group is let in to nothing yet (see `check`), so moving it lets in no one
            // but `gid`. On the open directory, so a symlink put at the path since is never
            // changed.
            std::os::unix::fs::fchown(&self.file, None, Some(gid)).map_err(|e| {
                if e.kind() == std::io::ErrorKind::PermissionDenied {
                    self.refuse(&format!(
                        "cannot be put in group {gid}: the node's user must be in it"
                    ))
                } else {
                    Error::Io(e)
                }
            })?;
        }
        if meta.mode() & 0o7777 != 0o710
            && let Err(e) = self.file.set_permissions(Permissions::from_mode(0o710))
        {
            // Back to the group it had, so a refused start leaves the directory as it was.
            // `check` made sure this user may give it that group.
            let was = meta.gid();
            if was != gid
                && let Err(back) = std::os::unix::fs::fchown(&self.file, None, Some(was))
            {
                return Err(self.refuse(&format!(
                    "could not be made 0710 ({e}), and was left in group {gid}: putting it \
                     back in group {was} failed ({back}); chgrp {was} it"
                )));
            }
            return Err(e.into());
        }
        Ok(())
    }

    fn refuse(&self, why: &str) -> Error {
        Error::Config(format!("{}: {} {why}", self.path.display(), self.what))
    }

    /// The directory's metadata, or why it is refused. Changes nothing.
    fn check(&self) -> Result<Metadata> {
        let meta = self.file.metadata()?;
        if meta.uid() != rustix::process::geteuid().as_raw() {
            return Err(self.refuse("belongs to another user"));
        }
        let mode = meta.mode() & 0o7777;
        let Some(gid) = self.group else {
            if mode & 0o077 != 0 {
                return Err(self.refuse("is open to group or others; chmod 700 it"));
            }
            return Ok(meta);
        };
        // To chown, -1 means "leave the group as it is": the directory would be opened to
        // the group it has, not to the one named.
        if gid == u32::MAX {
            return Err(self.refuse("cannot be put in group 4294967295 (-1): name a real group"));
        }
        if mode & 0o007 != 0 {
            return Err(self.refuse("is open to others; chmod 710 it"));
        }
        if mode & 0o020 != 0 {
            return Err(self.refuse("is writable by its group; chmod 710 it"));
        }
        if meta.gid() != gid && mode & 0o070 != 0 {
            return Err(self.refuse(&format!(
                "is open to group {}, not group {gid}; chgrp {gid} it",
                meta.gid()
            )));
        }
        // Told here, before anything is made in it, rather than by `chown` part way through
        // a start.
        if !may_give(gid)? {
            return Err(self.refuse(&format!(
                "cannot be put in group {gid}: the node's user must be in it"
            )));
        }
        // Moved into `gid`, it must be able to go back, or a start that failed part way
        // would leave it in the wrong group. The owner may give it only a group they are in.
        if meta.gid() != gid && !may_give(meta.gid())? {
            return Err(self.refuse(&format!(
                "is in group {}, which the node's user is not in, so it could not be put back \
                 if the start failed; chgrp {gid} it",
                meta.gid()
            )));
        }
        if extended_acl(&self.file)? {
            return Err(self.refuse(
                "has an access ACL beyond its mode, which mode 0710 would open to the users \
                 and groups it names; remove it (setfacl -b) or name no group",
            ));
        }
        if default_acl(&self.file)? {
            return Err(self.refuse(
                "has a default ACL, which what is made in it would take in place of the modes \
                 the node sets; remove it (setfacl -k) or name no group",
            ));
        }
        Ok(meta)
    }
}

/// Whether this process may give a file it owns the group `gid`: root may give any, anyone
/// else only their effective group or one of their groups (chown(2)).
fn may_give(gid: u32) -> Result<bool> {
    if rustix::process::geteuid().is_root() || rustix::process::getegid().as_raw() == gid {
        return Ok(true);
    }
    let groups = rustix::process::getgroups().map_err(io)?;
    Ok(groups.iter().any(|g| g.as_raw() == gid))
}

/// Whether the directory held has an access ACL with more in it than its mode bits show.
/// Most have none: a filesystem without ACLs, or a directory no one ran `setfacl` on.
fn extended_acl(dir: impl AsFd) -> Result<bool> {
    // The header and up to 31 entries: a longer ACL is extended whatever it holds.
    let mut acl = [0u8; 4 + 8 * 31];
    match rustix::fs::fgetxattr(dir, "system.posix_acl_access", &mut acl[..]) {
        Ok(len) => Ok(acl_is_extended(&acl[..len])),
        Err(rustix::io::Errno::NODATA | rustix::io::Errno::NOTSUP) => Ok(false),
        Err(rustix::io::Errno::RANGE) => Ok(true),
        Err(e) => Err(io(e)),
    }
}

/// Whether the directory held has a default ACL, of any kind: what is made in it takes that
/// ACL's entries ahead of the umask and of the mode it is made with.
fn default_acl(dir: impl AsFd) -> Result<bool> {
    let mut acl = [0u8; 4 + 8 * 31];
    match rustix::fs::fgetxattr(dir, "system.posix_acl_default", &mut acl[..]) {
        Ok(len) => Ok(len > 0),
        Err(rustix::io::Errno::NODATA | rustix::io::Errno::NOTSUP) => Ok(false),
        Err(rustix::io::Errno::RANGE) => Ok(true),
        Err(e) => Err(io(e)),
    }
}

/// Whether a `system.posix_acl_access` value holds anything beyond the owner, group and
/// others entries that the mode bits stand for: a named user or group, or a mask. Linux
/// writes it as a version (2) in four bytes, then one entry per eight bytes: a tag in two,
/// permissions in two and an id in four, all little-endian. Only those three entries and
/// nothing else is not extended; anything else, one not read among it, is.
fn acl_is_extended(xattr: &[u8]) -> bool {
    const VERSION: u32 = 2;
    const USER_OBJ: u16 = 0x01;
    const GROUP_OBJ: u16 = 0x04;
    const OTHER: u16 = 0x20;
    let Some((version, entries)) = xattr.split_first_chunk::<4>() else {
        return true;
    };
    if u32::from_le_bytes(*version) != VERSION || entries.len() != 3 * 8 {
        return true;
    }
    let (entries, _) = entries.as_chunks::<8>();
    entries.iter().any(|e| {
        !matches!(
            u16::from_le_bytes([e[0], e[1]]),
            USER_OBJ | GROUP_OBJ | OTHER
        )
    })
}

fn io(e: rustix::io::Errno) -> Error {
    Error::Io(e.into())
}

#[cfg(test)]
pub(crate) mod tests {
    use std::ffi::OsStr;
    use std::os::unix::process::CommandExt as _;

    use super::*;

    /// The uid and gid a test runs as when root would pass a check it is about.
    pub(crate) const TEST_USER: u32 = 4242;

    /// Whether [`TEST_USER`] may pass through `dir` and every directory above it.
    fn reachable(dir: &Path) -> bool {
        std::fs::canonicalize(dir).is_ok_and(|dir| {
            dir.ancestors()
                .all(|d| std::fs::metadata(d).is_ok_and(|m| m.is_dir() && m.mode() & 0o001 != 0))
        })
    }

    /// A directory of [`TEST_USER`]'s own, made by root, for a test run as that user: in the
    /// first temporary directory that user can reach. None, with the reason on stderr, where
    /// there is none.
    pub(crate) fn test_user_dir(name: &str) -> Option<PathBuf> {
        let bases = [
            std::env::temp_dir(),
            PathBuf::from("/tmp"),
            PathBuf::from("/var/tmp"),
            PathBuf::from("/dev/shm"),
        ];
        let Some(base) = bases.into_iter().find(|b| reachable(b)) else {
            eprintln!("skipped: no temporary directory here that uid {TEST_USER} can reach");
            return None;
        };
        let dir = base.join(format!(
            "nutflixd-{TEST_USER}-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        std::os::unix::fs::chown(&dir, Some(TEST_USER), Some(TEST_USER)).unwrap();
        chmod(&dir, 0o700);
        Some(dir)
    }

    /// Run test `name` (its path in this crate) again, alone, in a child process of uid and
    /// gid [`TEST_USER`] with no other groups, its temporary directory `tmp` (one of
    /// [`test_user_dir`]'s) and `env` set, and check that it ran and passed. Called as root.
    /// Skipped, with the reason on stderr, when that user cannot run the test binary here.
    pub(crate) fn rerun_as_test_user(name: &str, tmp: &Path, env: &[(&str, &OsStr)]) {
        let exe = std::env::current_exe().unwrap();
        let runs = exe.parent().is_some_and(reachable)
            && std::fs::metadata(&exe).is_ok_and(|m| m.mode() & 0o001 != 0);
        if !runs {
            eprintln!(
                "skipped: uid {TEST_USER} cannot run the test binary here ({})",
                exe.display()
            );
            return;
        }
        let mut child = std::process::Command::new(&exe);
        child
            .args(["--exact", name, "--test-threads=1"])
            .env("TMPDIR", tmp)
            .envs(env.iter().copied())
            .current_dir(tmp)
            .uid(TEST_USER)
            .gid(TEST_USER);
        let run = match child.output() {
            Ok(run) => run,
            Err(e) => {
                eprintln!("skipped: the test cannot run as uid {TEST_USER} here: {e}");
                return;
            }
        };
        let (out, err) = (
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr),
        );
        // Passed, and ran: a name that matched no test would pass too.
        assert!(
            run.status.success() && out.contains(" 1 passed"),
            "{out}\n{err}"
        );
    }

    /// The tags of ACL entries (acl.h), the id that every entry but a named user's or
    /// group's carries, and the attribute an access ACL is kept in.
    const USER_OBJ: u16 = 0x01;
    const USER: u16 = 0x02;
    const GROUP_OBJ: u16 = 0x04;
    const GROUP: u16 = 0x08;
    const MASK: u16 = 0x10;
    const OTHER: u16 = 0x20;
    const NONE: u32 = u32::MAX;
    const ACCESS_ACL: &str = "system.posix_acl_access";
    const DEFAULT_ACL: &str = "system.posix_acl_default";

    fn scratch(name: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("nutflixd-private-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn chmod(path: &Path, mode: u32) {
        std::fs::set_permissions(path, Permissions::from_mode(mode)).unwrap();
    }

    fn mode_and_gid(path: &Path) -> (u32, u32) {
        let meta = std::fs::symlink_metadata(path).unwrap();
        (meta.mode() & 0o7777, meta.gid())
    }

    fn egid() -> u32 {
        rustix::process::getegid().as_raw()
    }

    /// A gid this process may not give a file: one it is not in. Root may give any.
    fn foreign_gid() -> u32 {
        let mine: Vec<u32> = rustix::process::getgroups()
            .unwrap()
            .into_iter()
            .map(|g| g.as_raw())
            .collect();
        (1..60_000)
            .map(|g| 60_000 - g)
            .find(|g| *g != egid() && !mine.contains(g))
            .unwrap()
    }

    #[test]
    fn it_makes_the_directory_private_and_takes_it_again() {
        let d = scratch("make").join("mine");
        dir(&d, "test directory", None).unwrap();
        assert_eq!(mode_and_gid(&d).0, 0o700);
        dir(&d, "test directory", None).unwrap();
        // Its parent is not made for it.
        assert!(dir(&d.join("a").join("b"), "test directory", None).is_err());
    }

    #[test]
    fn it_refuses_what_is_open_linked_or_not_a_directory() {
        let d = scratch("refuse");
        let open = d.join("open");
        std::fs::create_dir(&open).unwrap();
        for mode in [0o710, 0o750, 0o705, 0o755, 0o777] {
            chmod(&open, mode);
            let e = dir(&open, "test directory", None).unwrap_err().to_string();
            assert!(
                e.contains("test directory is open to group or others"),
                "{e}"
            );
        }
        let real = d.join("real");
        dir(&real, "test directory", None).unwrap();
        let link = d.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        // However the path spells it: `link/.` and `link/` open the directory behind it
        // with O_NOFOLLOW alone.
        let spellings = [
            link.clone(),
            link.join("."),
            PathBuf::from(format!("{}/", link.display())),
        ];
        for path in &spellings {
            for group in [None, Some(egid())] {
                let e = dir(path, "test directory", group).unwrap_err().to_string();
                assert!(e.contains("symlink is refused"), "{}: {e}", path.display());
            }
        }
        // The directory behind the link was not touched.
        assert_eq!(mode_and_gid(&real).0, 0o700);
        // The same spellings of the directory itself name it.
        dir(&real.join("."), "test directory", None).unwrap();
        dir(
            &PathBuf::from(format!("{}/", real.display())),
            "test directory",
            None,
        )
        .unwrap();
        // A path that does not end in a directory's own name.
        for path in [real.join(".."), PathBuf::from("/")] {
            let e = dir(&path, "test directory", None).unwrap_err().to_string();
            assert!(
                e.contains("ends in its own name"),
                "{}: {e}",
                path.display()
            );
        }
        let file = d.join("file");
        std::fs::write(&file, b"").unwrap();
        assert!(dir(&file, "test directory", None).is_err());
        assert!(dir(&file, "test directory", Some(egid())).is_err());
    }

    #[test]
    fn dot_is_the_working_directory_checked_like_any_other() {
        // `.` is read from `base` here, as `open` reads it from the working directory: the
        // process's own is not changed under the tests that run beside this one.
        let d = scratch("dot");
        chmod(&d, 0o700);
        let base = File::open(&d).unwrap();
        let dot = Path::new(".");
        let held = open_at(&base, dot, "test directory", None).unwrap();
        held.grant().unwrap();
        let held = File::from(OwnedFd::from(held)).metadata().unwrap();
        let real = std::fs::metadata(&d).unwrap();
        assert_eq!((held.dev(), held.ino()), (real.dev(), real.ino()));
        assert_eq!(mode_and_gid(&d).0, 0o700);
        // Checked as it is: open to its group, it is refused, and left as it was.
        chmod(&d, 0o750);
        let e = open_at(&base, dot, "test directory", None)
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("test directory is open to group or others"),
            "{e}"
        );
        assert_eq!(mode_and_gid(&d).0, 0o750);
        // A name relative to it is still a name, made and checked in it.
        chmod(&d, 0o700);
        open_at(&base, Path::new("keys"), "test directory", None).unwrap();
        assert_eq!(mode_and_gid(&d.join("keys")).0, 0o700);

        // In the process's own working directory, `.` is checked too: whatever is found
        // there, it is not refused for want of a name.
        if let Err(e) = dir(dot, "test directory", None) {
            assert!(!e.to_string().contains("ends in its own name"), "{e}");
        }
    }

    #[test]
    fn it_keeps_what_it_checked() {
        let d = scratch("held");
        let path = d.join("mine");
        let held = File::from(dir(&path, "test directory", None).unwrap());
        // The checked directory moves away and another takes its path.
        std::fs::rename(&path, d.join("moved")).unwrap();
        std::fs::create_dir(&path).unwrap();
        let (moved, now) = (
            std::fs::metadata(d.join("moved")).unwrap(),
            std::fs::metadata(&path).unwrap(),
        );
        let held = held.metadata().unwrap();
        assert_eq!((held.dev(), held.ino()), (moved.dev(), moved.ino()));
        assert_ne!(held.ino(), now.ino());
    }

    #[test]
    fn a_group_may_pass_through_and_list_nothing() {
        let d = scratch("group");
        let g = egid();
        // Made: 0710 in the group.
        let made = d.join("made");
        dir(&made, "test directory", Some(g)).unwrap();
        assert_eq!(mode_and_gid(&made), (0o710, g));
        // Taken again unchanged; and a private one of the group is opened to it, while one
        // its group could list is closed down to passing through.
        dir(&made, "test directory", Some(g)).unwrap();
        assert_eq!(mode_and_gid(&made), (0o710, g));
        for mode in [0o700, 0o750, 0o740, 0o2710] {
            chmod(&made, mode);
            dir(&made, "test directory", Some(g)).unwrap();
            assert_eq!(mode_and_gid(&made), (0o710, g), "{mode:o}");
        }
    }

    #[test]
    fn open_changes_nothing_and_grant_checks_again() {
        let d = scratch("two-steps");
        let path = d.join("private");
        dir(&path, "test directory", None).unwrap();
        let g = egid();
        // Checked for the group, and left as it was until it is granted.
        let checked = open(&path, "test directory", Some(g)).unwrap();
        assert_eq!(mode_and_gid(&path), (0o700, g));
        checked.grant().unwrap();
        assert_eq!(mode_and_gid(&path), (0o710, g));
        // What changed in between is checked again: opened to others since, it is refused
        // and left as it is.
        chmod(&path, 0o700);
        let checked = open(&path, "test directory", Some(g)).unwrap();
        chmod(&path, 0o701);
        let e = checked.grant().unwrap_err().to_string();
        assert!(e.contains("is open to others"), "{e}");
        assert_eq!(mode_and_gid(&path), (0o701, g));
    }

    #[test]
    fn a_group_s_directory_refuses_others_writers_and_another_group() {
        let d = scratch("group-refuse");
        let g = egid();
        let path = d.join("shared");
        std::fs::create_dir(&path).unwrap();
        for (mode, why) in [
            (0o711, "is open to others; chmod 710 it"),
            (0o715, "is open to others; chmod 710 it"),
            (0o730, "is writable by its group; chmod 710 it"),
            (0o770, "is writable by its group; chmod 710 it"),
        ] {
            chmod(&path, mode);
            let e = dir(&path, "test directory", Some(g))
                .unwrap_err()
                .to_string();
            assert!(e.contains(why), "{mode:o}: {e}");
            // Refused, and left as it was.
            assert_eq!(mode_and_gid(&path), (mode, g));
        }
        // Open to its own group, which is not the one named: never moved to the other.
        let other = foreign_gid();
        for mode in [0o710, 0o750] {
            chmod(&path, mode);
            let e = dir(&path, "test directory", Some(other))
                .unwrap_err()
                .to_string();
            assert!(
                e.contains(&format!("is open to group {g}, not group {other}")),
                "{e}"
            );
            assert_eq!(mode_and_gid(&path), (mode, g));
        }
    }

    #[test]
    fn a_group_of_minus_one_is_refused_and_nothing_is_opened() {
        let d = scratch("minus-one");
        let path = d.join("private");
        dir(&path, "test directory", None).unwrap();
        let e = dir(&path, "test directory", Some(u32::MAX))
            .unwrap_err()
            .to_string();
        assert!(e.contains("name a real group"), "{e}");
        assert_eq!(mode_and_gid(&path), (0o700, egid()));
    }

    #[test]
    fn a_private_directory_moves_only_to_a_group_the_user_is_in() {
        let d = scratch("group-move");
        let path = d.join("private");
        dir(&path, "test directory", None).unwrap();
        let other = foreign_gid();
        let moved = dir(&path, "test directory", Some(other));
        if rustix::process::geteuid().is_root() {
            // Root may give a directory any group.
            moved.unwrap();
            assert_eq!(mode_and_gid(&path), (0o710, other));
        } else {
            let e = moved.unwrap_err().to_string();
            assert!(e.contains("the node's user must be in it"), "{e}");
            // Nothing was opened to anyone.
            assert_eq!(mode_and_gid(&path), (0o700, egid()));
        }
    }

    /// A directory in a group its owner is not in: the owner may move it out of that group
    /// but not back, so a start that failed part way could not put it back. Only root can
    /// make one; it then runs the rest of this test as another user, with no groups but its
    /// own. Anyone else skips it.
    #[test]
    fn a_directory_its_user_could_not_put_back_in_its_group_is_refused() {
        const NAME: &str =
            "private::tests::a_directory_its_user_could_not_put_back_in_its_group_is_refused";
        const DIR: &str = "NUTFLIXD_TEST_DIR";
        // A group the test user is not in.
        const NOT_IN: u32 = TEST_USER + 101;
        let Some(d) = std::env::var_os(DIR).map(PathBuf::from) else {
            if !rustix::process::geteuid().is_root() {
                eprintln!("skipped: only root can make a directory in a group its owner is not in");
                return;
            }
            let Some(d) = test_user_dir("not-back") else {
                return;
            };
            for name in ["refused", "moved"] {
                let p = d.join(name);
                std::fs::create_dir(&p).unwrap();
                std::os::unix::fs::chown(&p, Some(TEST_USER), Some(NOT_IN)).unwrap();
                chmod(&p, 0o700);
            }
            rerun_as_test_user(NAME, &d, &[(DIR, d.as_os_str())]);
            return;
        };
        assert_eq!(rustix::process::geteuid().as_raw(), TEST_USER);
        // What makes it so: its owner moves it into their own group, and cannot move it
        // back.
        let moved = File::open(d.join("moved")).unwrap();
        std::os::unix::fs::fchown(&moved, None, Some(TEST_USER)).unwrap();
        let back = std::os::unix::fs::fchown(&moved, None, Some(NOT_IN)).unwrap_err();
        assert_eq!(back.kind(), std::io::ErrorKind::PermissionDenied);
        // So a grouped start is refused before anything is changed.
        let path = d.join("refused");
        let e = dir(&path, "test directory", Some(TEST_USER))
            .unwrap_err()
            .to_string();
        assert!(e.contains("could not be put back"), "{e}");
        assert_eq!(mode_and_gid(&path), (0o700, NOT_IN));
        // Without a group it is private as it is: its group is let in to nothing.
        dir(&path, "test directory", None).unwrap();
        assert_eq!(mode_and_gid(&path), (0o700, NOT_IN));
    }

    /// `system.posix_acl_access` as Linux writes it, from (tag, permissions, id) entries.
    fn acl(entries: &[(u16, u16, u32)]) -> Vec<u8> {
        let mut xattr = 2u32.to_le_bytes().to_vec();
        for (tag, perm, id) in entries {
            xattr.extend(tag.to_le_bytes());
            xattr.extend(perm.to_le_bytes());
            xattr.extend(id.to_le_bytes());
        }
        xattr
    }

    #[test]
    fn an_acl_is_extended_by_anything_its_mode_does_not_show() {
        let base = [(USER_OBJ, 7, NONE), (GROUP_OBJ, 0, NONE), (OTHER, 0, NONE)];
        assert!(!acl_is_extended(&acl(&base)));
        // A named user or group, kept shut by a mask of nothing; a mask alone.
        let named_user = [
            (USER_OBJ, 7, NONE),
            (USER, 1, TEST_USER),
            (GROUP_OBJ, 0, NONE),
            (MASK, 0, NONE),
            (OTHER, 0, NONE),
        ];
        let named_group = [
            (USER_OBJ, 7, NONE),
            (GROUP_OBJ, 0, NONE),
            (GROUP, 1, TEST_USER),
            (MASK, 0, NONE),
            (OTHER, 0, NONE),
        ];
        let mask = [
            (USER_OBJ, 7, NONE),
            (GROUP_OBJ, 0, NONE),
            (MASK, 0, NONE),
            (OTHER, 0, NONE),
        ];
        for entries in [&named_user[..], &named_group[..], &mask[..]] {
            assert!(acl_is_extended(&acl(entries)), "{entries:?}");
        }
        // Three entries, one of them not a base entry.
        let three = [(USER_OBJ, 7, NONE), (USER, 1, TEST_USER), (OTHER, 0, NONE)];
        assert!(acl_is_extended(&acl(&three)));
        // What is not read counts as extended: another version, a cut entry, too few
        // entries, nothing at all.
        let mut version = acl(&base);
        version[0] = 1;
        let whole = acl(&base);
        let (two, none) = (acl(&base[..2]), acl(&[]));
        let unread: [&[u8]; 5] = [&version, &whole[..27], &two, &none, &[]];
        for xattr in unread {
            assert!(acl_is_extended(xattr), "{xattr:?}");
        }
    }

    #[test]
    fn a_directory_with_an_acl_beyond_its_mode_is_not_given_to_a_group() {
        // A user named in its ACL, as `setfacl -m u:4242:x` leaves one, with the mask that
        // mode 0700 shows: nothing, so the entry lets that user in to nothing for now. Set
        // as setfacl sets it, in the kernel's own format.
        let named = acl(&[
            (USER_OBJ, 7, NONE),
            (USER, 1, TEST_USER),
            (GROUP_OBJ, 0, NONE),
            (MASK, 0, NONE),
            (OTHER, 0, NONE),
        ]);
        let flags = rustix::fs::XattrFlags::empty();
        // In the temporary directory, or else in shared memory: a filesystem that keeps ACLs.
        let bases = [std::env::temp_dir(), PathBuf::from("/dev/shm")];
        let mut set = None;
        for base in bases {
            let d = base.join(format!("nutflixd-private-{}-acl", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            if std::fs::create_dir_all(&d).is_err() {
                continue;
            }
            let path = d.join("private");
            dir(&path, "test directory", None).unwrap();
            let held = File::open(&path).unwrap();
            match rustix::fs::fsetxattr(&held, ACCESS_ACL, &named, flags) {
                Ok(()) => {
                    set = Some((path, held));
                    break;
                }
                Err(rustix::io::Errno::NOTSUP) => {
                    let _ = std::fs::remove_dir_all(&d);
                }
                Err(e) => panic!("{e}"),
            }
        }
        let Some((path, held)) = set else {
            eprintln!("skipped: no filesystem with ACLs here to make a directory in");
            return;
        };
        assert_eq!(mode_and_gid(&path), (0o700, egid()));
        // Without a group it is private as it is.
        dir(&path, "test directory", None).unwrap();
        // With one, 0710 would let the named user pass through too: refused, and left as it
        // was.
        let e = dir(&path, "test directory", Some(egid()))
            .unwrap_err()
            .to_string();
        assert!(e.contains("has an access ACL beyond its mode"), "{e}");
        assert_eq!(mode_and_gid(&path), (0o700, egid()));
        // Once the ACL is gone (`setfacl -b`), it is given to the group as any other.
        rustix::fs::fremovexattr(&held, ACCESS_ACL).unwrap();
        // But not with a default ACL, of any kind: what is made in it (the socket) would take
        // its entries, here a group entry that lets the group in to nothing, in place of the
        // modes the node sets. Refused with the directory left as it was.
        chmod(&path, 0o700);
        let plain = acl(&[(USER_OBJ, 7, NONE), (GROUP_OBJ, 0, NONE), (OTHER, 0, NONE)]);
        for default in [&named, &plain] {
            rustix::fs::fsetxattr(&held, DEFAULT_ACL, default, flags).unwrap();
            let e = dir(&path, "test directory", Some(egid()))
                .unwrap_err()
                .to_string();
            assert!(e.contains("has a default ACL"), "{e}");
            assert_eq!(mode_and_gid(&path), (0o700, egid()));
            // Without a group it is private as it is: no one but its owner enters it.
            dir(&path, "test directory", None).unwrap();
        }
        rustix::fs::fremovexattr(&held, DEFAULT_ACL).unwrap();
        dir(&path, "test directory", Some(egid())).unwrap();
        assert_eq!(mode_and_gid(&path), (0o710, egid()));
        // Shared memory is not cleared between runs.
        drop(held);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
