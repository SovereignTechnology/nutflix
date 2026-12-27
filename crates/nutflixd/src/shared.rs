//! The lock on a library's directory (`docs/nfx/control.md` §4.7). A node's library
//! ([`crate::library`]) and a desktop viewer started on the same directory both change
//! `kept.json` and `published.json` there, and both delete files on the strength of the two.
//! Each holds [`LOCK_FILE`] from its read of them to its write, or to the last file deleted on
//! what it read, so that neither writes over what the other wrote meanwhile, nor deletes what
//! the other has just come to protect.
//!
//! - **Held briefly**: never across a network wait or the node's work for a change. A deletion
//!   that would take longer than [`STEP`] is done in steps, the lock let go of between two
//!   ([`BETWEEN`]), and each step reads again what is protected.
//! - **Waited for at most [`LOCK_WAIT`]**, asleep and not on a thread of the runtime. Past
//!   that nothing is done under that hold, and the change is refused: the other program hangs,
//!   or is stopped. What a change did under an earlier hold of its own stays.
//! - **Taken last**: after the lock a program keeps its own changes in order with, and after the
//!   lock a daemon lets go of videos under ([`crate::daemon::Daemon::letting_go`]). A
//!   function that needs it takes the [`Held`] its caller has, so that none waits for itself:
//!   a flock belongs to the file as it was opened, and a second open in one process waits as
//!   another process does.
//!
//! A flock goes when the process that holds it ends, however it ends, so none is ever left
//! behind; the file stays, empty.

use std::fs::{File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use rustix::fs::{AtFlags, FileType, Mode, OFlags};
use tokio::time::Instant;

/// The lock file, beside `kept.json` (mode 0600, always empty).
pub const LOCK_FILE: &str = "library.lock";
/// How long a change waits for the other program at most. Many times what one hold takes.
pub const LOCK_WAIT: Duration = Duration::from_secs(10);
/// How long one hold deletes files before it lets the other program in.
pub const STEP: Duration = Duration::from_secs(1);
/// How long the lock is left free between two steps: several times [`POLL`], so that a program
/// that waits for it gets it.
pub const BETWEEN: Duration = Duration::from_millis(100);
/// How often a lock another program holds is tried again.
const POLL: Duration = Duration::from_millis(20);

/// The lock on a library's directory, held until every clone of this is dropped. A clone goes
/// with work done off the runtime, so that the lock outlives a call cut off while that runs.
#[derive(Debug, Clone)]
pub struct Held {
    dir: PathBuf,
    _lock: Arc<File>,
}

impl Held {
    /// Take the lock on `dir`, waiting at most [`LOCK_WAIT`]. [`io::ErrorKind::TimedOut`] when
    /// another holds it for all of that; any other error when it cannot be taken at all (the
    /// directory is not there, say). The caller then does nothing of what it wanted it for.
    pub async fn take(dir: &Path) -> io::Result<Self> {
        Self::take_by(dir, Instant::now() + LOCK_WAIT).await
    }

    /// [`Held::take`], waiting until `by` at most, and no longer than [`LOCK_WAIT`].
    pub async fn take_by(dir: &Path, by: Instant) -> io::Result<Self> {
        let by = by.min(Instant::now() + LOCK_WAIT);
        loop {
            if let Some(held) = Self::try_take(dir)? {
                return Ok(held);
            }
            if Instant::now() >= by {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "another program holds {LOCK_FILE} (a node or a viewer on the same \
                         directory that hangs, or is stopped), so what needed it was not done"
                    ),
                ));
            }
            tokio::time::sleep(POLL).await;
        }
    }

    /// The lock on `dir` if it is free now, `None` while another holds it.
    pub fn try_take(dir: &Path) -> io::Result<Option<Self>> {
        let dir = if dir.as_os_str().is_empty() {
            Path::new(".")
        } else {
            dir
        };
        let at = rustix::fs::open(
            dir,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        loop {
            let lock = crate::private::open_lock(&at, LOCK_FILE)?;
            let opened = rustix::fs::fstat(&lock)?;
            if !FileType::from_raw_mode(opened.st_mode).is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{LOCK_FILE} is not a regular file"),
                ));
            }
            match lock.try_lock() {
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => return Ok(None),
                Err(TryLockError::Error(e)) => return Err(e),
            }
            // Removed, or another put in its place, between the open and the lock: who opens
            // it next locks another file, so this one locks nothing out.
            match rustix::fs::statat(&at, LOCK_FILE, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(now) if (now.st_dev, now.st_ino) == (opened.st_dev, opened.st_ino) => {}
                Ok(_) | Err(rustix::io::Errno::NOENT) => continue,
                Err(e) => return Err(e.into()),
            }
            crate::private::own_alone(&lock)?;
            return Ok(Some(Self {
                dir: dir.to_path_buf(),
                _lock: Arc::new(lock),
            }));
        }
    }

    /// The lock on `dir`, which nothing in a test holds. Waited for all the same: a child that a
    /// test beside it starts has this process's files open until its own program runs, and so a
    /// lock just let go of.
    #[cfg(test)]
    pub(crate) fn take_blocking(dir: &Path) -> Self {
        let by = Instant::now() + LOCK_WAIT;
        loop {
            if let Some(held) = Self::try_take(dir).unwrap() {
                return held;
            }
            assert!(Instant::now() < by, "another holds it");
            std::thread::sleep(POLL);
        }
    }

    /// The directory it locks.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("nutflixd-shared-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// One holder at a time, whichever open of the file it came by; a clone holds it as long as
    /// the one it was made from; and who waits gets it once it is let go of.
    #[tokio::test]
    async fn one_holds_it_at_a_time_and_a_waiter_gets_it_once_it_is_free() {
        let dir = tmp("one");
        let held = Held::take(&dir).await.unwrap();
        assert_eq!(held.dir(), dir);
        let mode = std::fs::metadata(dir.join(LOCK_FILE))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o7777, 0o600);
        // Open for writing, as an exclusive flock on NFS needs.
        let open = rustix::fs::fcntl_getfl(&*held._lock).unwrap();
        assert_eq!(open & OFlags::RWMODE, OFlags::WRONLY);
        assert!(Held::try_take(&dir).unwrap().is_none());
        let clone = held.clone();
        drop(held);
        assert!(Held::try_take(&dir).unwrap().is_none(), "the clone's still");
        let waiting = tokio::spawn({
            let dir = dir.clone();
            async move { Held::take(&dir).await.map(drop) }
        });
        tokio::time::sleep(POLL * 5).await;
        assert!(!waiting.is_finished());
        drop(clone);
        waiting.await.unwrap().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The wait ends when it says, and a lock that cannot be taken is an error at once: no
    /// directory, or something else at its name.
    #[tokio::test]
    async fn a_wait_ends_and_what_cannot_be_locked_is_refused_at_once() {
        let dir = tmp("late");
        let held = Held::take(&dir).await.unwrap();
        let by = Instant::now() + POLL * 3;
        let late = Held::take_by(&dir, by).await.unwrap_err();
        assert_eq!(late.kind(), io::ErrorKind::TimedOut, "{late}");
        assert!(Instant::now() >= by);
        drop(held);

        let gone = Held::take(&dir.join("gone")).await.unwrap_err();
        assert_eq!(gone.kind(), io::ErrorKind::NotFound, "{gone}");
        std::fs::remove_file(dir.join(LOCK_FILE)).unwrap();
        std::os::unix::fs::symlink(dir.join("elsewhere"), dir.join(LOCK_FILE)).unwrap();
        assert!(Held::take(&dir).await.is_err(), "a symlink");
        assert!(!dir.join("elsewhere").exists(), "and it is not followed");
        std::fs::remove_file(dir.join(LOCK_FILE)).unwrap();
        std::fs::create_dir(dir.join(LOCK_FILE)).unwrap();
        assert!(Held::take(&dir).await.is_err(), "a directory");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A lock file removed while it is held locks out no one who comes after; the next holder
    /// locks the file that is there now, and so does everyone after it.
    #[tokio::test]
    async fn the_file_there_now_is_the_one_locked() {
        let dir = tmp("removed");
        let old = Held::take(&dir).await.unwrap();
        std::fs::remove_file(dir.join(LOCK_FILE)).unwrap();
        let new = Held::take(&dir).await.unwrap();
        drop(old);
        assert!(Held::try_take(&dir).unwrap().is_none());
        drop(new);
        // Waited for: a child process that a test beside this one starts has a copy of the
        // lock let go of until it runs its program.
        drop(Held::take(&dir).await.unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
