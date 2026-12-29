//! What the window and the tray icon's program (`nutflix-tray`) share: each starts the other,
//! and the icon knows whether a window is open (ADR 0113, decision 9). The window speaks no
//! D-Bus, so all that passes between the two is a program started and a file's lock.

use std::fs::{File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use rustix::fs::{FlockOperation, OFlags, flock};
use rustix::io::Errno;
use rustix::process::{WaitOptions, wait};

use crate::node::{self, Launched};

/// The file, in `$XDG_RUNTIME_DIR`, that every open window holds a lock on.
const LOCK: &str = "nutflix-manager.lock";

/// The variable a desktop's leave to come to the front is handed over in.
const TOKEN: &str = "XDG_ACTIVATION_TOKEN";

fn lock_file(runtime: &Path) -> Option<File> {
    if !runtime.is_absolute() {
        return None;
    }
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(OFlags::NOFOLLOW.bits() as i32)
        .open(runtime.join(LOCK))
        .ok()
}

/// Say that a window is open, for as long as what this returns lives. `None` when that
/// cannot be said: the icon then offers another window.
pub fn window_opens(runtime: &Path) -> Option<File> {
    let lock = lock_file(runtime)?;
    // Shared, since more than one window may be open. The icon holds it alone for the moment
    // it looks.
    for _ in 0..20 {
        match flock(&lock, FlockOperation::NonBlockingLockShared) {
            Ok(()) => return Some(lock),
            Err(Errno::WOULDBLOCK) => std::thread::sleep(Duration::from_millis(5)),
            Err(_) => return None,
        }
    }
    None
}

/// Whether a window is open.
pub fn window_is_open(runtime: &Path) -> bool {
    lock_file(runtime).is_some_and(|lock| {
        flock(&lock, FlockOperation::NonBlockingLockExclusive) == Err(Errno::WOULDBLOCK)
    })
}

/// Start the icon's program, where it is installed beside this one. One that runs already
/// keeps the icon, and the new one ends at once. This makes no thread, since the window goes
/// into its sandbox as the only one; [`see_out`] is for after that.
pub fn start_icon() {
    if let Ok(icon) = node::sibling("nutflix-tray") {
        let _ = apart(Command::new(icon)).spawn();
    }
}

/// Wait in the background for all that this process started to end, so that nothing is left of
/// it then: the icon's program, and a node that the window before this one started, in this
/// same process. For a window that starts nothing more itself.
pub fn see_out() {
    let wait = || {
        while !matches!(wait(WaitOptions::empty()), Err(Errno::CHILD)) {}
    };
    let _ = std::thread::Builder::new()
        .name("reaper".into())
        .spawn(wait);
}

/// Start the window as its user does, with no option. `token` is the desktop's leave to come
/// to the front, given with a click.
pub fn open_window(token: Option<String>) -> Result<Launched, String> {
    let mut window = apart(Command::new(node::sibling("nutflix-manager")?));
    if let Some(token) = token {
        window.env(TOKEN, token);
    }
    node::launch(window, || {})
}

/// `cmd` on its own: no terminal, a process group of its own, and none of this program's own
/// leave to come to the front.
fn apart(mut cmd: Command) -> Command {
    cmd.env_remove(TOKEN)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    cmd
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    #[test]
    fn a_window_is_open_while_any_of_them_holds_the_lock() {
        let dir = std::env::temp_dir().join(format!("nutflix-tray-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        assert!(!window_is_open(&dir));
        let first = window_opens(&dir).unwrap();
        let second = window_opens(&dir).unwrap();
        assert!(window_is_open(&dir));
        let mode = first.metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        drop(first);
        assert!(window_is_open(&dir));
        drop(second);
        // A test beside this one that starts a program gives it a copy of the lock until that
        // program runs.
        for _ in 0..1000 {
            if !window_is_open(&dir) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!window_is_open(&dir));
        assert!(window_opens(Path::new("relative")).is_none());
        assert!(!window_is_open(Path::new("relative")));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
