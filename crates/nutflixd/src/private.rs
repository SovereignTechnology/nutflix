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
/// user must be in the group.
///
/// Refused, with or without `group`: a symlink (it is not followed, however the path
/// spells it), anything that is not a directory, another user's directory, and a path that
/// does not end in the directory's own name (`/`, `..`). `.` alone is the working directory,
/// checked like any other. Without `group`: a directory open to group or others. With it:
/// one open to others, writable by its group, or open to a group other than `group`; and a
/// `group` of -1, which `chown` reads as "no change".
///
/// The directory is returned open, as it was checked: work relative to it, and a directory
/// put at the same path afterwards is never used.
pub fn dir(dir: &Path, what: &str, group: Option<u32>) -> Result<OwnedFd> {
    open(dir, what, group)?.grant()
}

/// [`dir`] in two steps: this one creates the directory if it is not there, opens it and
/// checks it, and changes nothing of one that is there. [`Private::grant`] then gives it to
/// the group. A caller that serializes the users of a directory (the control socket's lock)
/// takes its lock in between, so a start that is refused changes nothing.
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

/// A directory [`open`] checked, held open, and not yet given to its group.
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

impl Private {
    /// Check the directory again, as it is now, and with a group named, move it into that
    /// group and make it 0710. Returned open, as [`dir`] returns it.
    pub fn grant(self) -> Result<OwnedFd> {
        let meta = self.check()?;
        let Some(gid) = self.group else {
            return Ok(self.file.into());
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
            if meta.gid() != gid {
                let _ = std::os::unix::fs::fchown(&self.file, None, Some(meta.gid()));
            }
            return Err(e.into());
        }
        Ok(self.file.into())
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
        Ok(meta)
    }
}

fn io(e: rustix::io::Errno) -> Error {
    Error::Io(e.into())
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let held = File::from(held.grant().unwrap()).metadata().unwrap();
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
}
