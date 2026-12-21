//! `nutflixd run --control`: the control socket, served beside the node it manages
//! (`docs/nfx/control.md` §1).

use std::fs::File;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;
use tokio::task::JoinHandle;

use super::handler::{self, KEYS_DIR, Manager, Pinned};
use super::server::{Listener, Options};
use crate::daemon::{Config, Daemon};
use crate::key::KeyDir;
use crate::{Error, Result};

/// How long a stopping node waits for the requests still running (a `publish` can take
/// minutes) before it cuts them off: a client never holds up a stop for longer.
pub const DRAIN: Duration = Duration::from_secs(10);

/// What `run --control` was given.
#[derive(Debug, Clone)]
pub struct ControlOptions {
    pub socket: Options,
    /// Which settings the command line fixed.
    pub pinned: Pinned,
}

/// The control socket, served, and the node behind it.
pub struct Served {
    manager: Arc<Manager>,
    stop: watch::Sender<bool>,
    serving: JoinHandle<()>,
    quit: watch::Receiver<bool>,
    broken: watch::Receiver<bool>,
    /// The control directory's lock, held past the listener until this is dropped.
    lock: File,
}

impl Served {
    /// Bind the socket, then start the node on `base` and its settings file, then serve.
    /// A second node on the same socket stops at the bind, before it touches the store.
    ///
    /// The state directory is the user's alone: made 0700 if it is not there, and refused if
    /// it is a symlink, another user's, or open to group or others. (`run` without
    /// `--control` neither checks it nor writes in it.)
    pub async fn start(base: Config, options: ControlOptions) -> Result<Self> {
        let state = handler::state_dir(&base);
        if let Some(parent) = state.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        drop(crate::private::dir(&state, "state directory", None)?);
        // Made now, so that the socket's directory is compared with it as it is.
        let keys = state.join(KEYS_DIR);
        KeyDir::open(&keys)?;
        // The store too (the node would make it at its start): a socket's directory not
        // there yet is then above none of the three, and the bind makes it.
        std::fs::create_dir_all(&base.store)?;
        apart(&options.socket, &keys, &state, &base.store)?;
        let listener = Listener::bind(options.socket)?;
        let lock = listener.lock()?;
        let manager = Manager::start(base, options.pinned).await?;
        let quit = listener.quit();
        let broken = manager.broken();
        let (stop, stopping) = watch::channel(false);
        crate::status!("control: {}", listener.path().display());
        let serving = tokio::spawn(listener.serve(Arc::clone(&manager), stopping));
        Ok(Self {
            manager,
            stop,
            serving,
            quit,
            broken,
            lock,
        })
    }

    /// The control directory's lock, as a descriptor of its own: while it is open no other
    /// node takes the directory, after this one has stopped serving too. `run` keeps it until
    /// the process exits, past what a stop cut off and may still write.
    pub fn lock(&self) -> std::io::Result<File> {
        self.lock.try_clone()
    }

    /// The daemon running now; `None` while it starts again.
    #[must_use]
    pub fn daemon(&self) -> Option<Arc<Daemon>> {
        self.manager.daemon()
    }

    /// Returns once a client has asked the node to shut down (`shutdown`), or the node could
    /// not be started again after its settings changed.
    pub async fn stopped(&mut self) {
        tokio::select! {
            _ = self.quit.wait_for(|q| *q) => {}
            _ = self.broken.wait_for(|b| *b) => {}
        }
    }

    /// Stop serving: wait at most [`DRAIN`] for the requests running, then cut them off (a
    /// `publish` copying a package stops at its next file or mebibyte) and stop the node. An
    /// error when the node had stopped for want of settings it could start on. The lock on
    /// the control directory is let go of last.
    pub async fn shutdown(mut self) -> Result<()> {
        self.stop.send_replace(true);
        if tokio::time::timeout(DRAIN, &mut self.serving)
            .await
            .is_err()
        {
            crate::status!("control: requests still running at the stop were cut off");
            self.manager.cut_off();
            self.serving.abort();
            let _ = (&mut self.serving).await;
        }
        self.manager.shutdown().await;
        if *self.broken.borrow() {
            return Err(Error::Config(
                "the node could not start again on its settings, new or old: see above".into(),
            ));
        }
        Ok(())
    }
}

/// Refuse a control socket in the key directory, and, with a group, in the state directory,
/// the store or the key directory or in any directory above one of them: the group's members
/// may pass through the socket's directory to any name in it they know, and on from there.
/// Directories are told apart by device and inode, so no spelling of a path, symlink or `..`
/// hides one.
fn apart(socket: &Options, keys: &Path, state: &Path, store: &Path) -> Result<()> {
    let Some(dir) = socket.path.parent() else {
        return Ok(());
    };
    let Ok(here) = std::fs::metadata(dir) else {
        // Not there yet: made by the bind, so none of these.
        return Ok(());
    };
    let here = (here.dev(), here.ino());
    if std::fs::metadata(keys).is_ok_and(|m| (m.dev(), m.ino()) == here) {
        return Err(Error::Config(format!(
            "--control {}: the socket's directory is the key directory; give it one of its own",
            socket.path.display()
        )));
    }
    if socket.group.is_some() && [state, store, keys].iter().any(|p| is_or_above(here, p)) {
        return Err(Error::Config(format!(
            "--control {}: a socket given to a group must not be in the node's state \
             directory, its store or its key directory, nor in a directory above one of them; \
             give it one of its own",
            socket.path.display()
        )));
    }
    Ok(())
}

/// Whether the directory `dir` (its device and inode) is `path` or a directory above it, as
/// the file system has them: up through `..`, past any symlink on the way. A `path` that is
/// not there yet is looked at from the nearest directory above it that is.
fn is_or_above(dir: (u64, u64), path: &Path) -> bool {
    let mut at = if path.is_absolute() {
        path.to_path_buf()
    } else {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(path),
            Err(_) => return false,
        }
    };
    let mut meta = loop {
        match std::fs::metadata(&at) {
            Ok(meta) => break meta,
            Err(_) if at.pop() => {}
            Err(_) => return false,
        }
    };
    // A path is at most 4096 bytes, so this is never reached before the root.
    for _ in 0..4096 {
        let id = (meta.dev(), meta.ino());
        if id == dir {
            return true;
        }
        at.push("..");
        match std::fs::metadata(&at) {
            // The root is its own parent.
            Ok(up) if (up.dev(), up.ino()) == id => return false,
            Ok(up) => meta = up,
            Err(_) => return false,
        }
    }
    false
}

/// The gid `group` names: a number as it is, or a name looked up in `/etc/group`. A group
/// known only through another source (LDAP, systemd's dynamic users) is named by its number.
pub fn group_id(group: &str) -> Result<u32> {
    if !group.is_empty() && group.bytes().all(|b| b.is_ascii_digit()) {
        return group
            .parse()
            .map_err(|_| Error::Config(format!("--control-group {group}: not a gid")));
    }
    let groups = std::fs::read_to_string("/etc/group").unwrap_or_default();
    gid_in(&groups, group).ok_or_else(|| {
        Error::Config(format!(
            "--control-group {group}: no such group in /etc/group; give its number"
        ))
    })
}

/// The gid of the group named `name` in the text of `/etc/group`.
fn gid_in(groups: &str, name: &str) -> Option<u32> {
    groups.lines().find_map(|line| {
        let mut fields = line.split(':');
        let (Some(n), Some(_), Some(gid)) = (fields.next(), fields.next(), fields.next()) else {
            return None;
        };
        (n == name).then(|| gid.parse().ok()).flatten()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_group_is_named_by_its_number_or_its_name() {
        let groups = "root:x:0:\nwheel:x:10:me\n# a comment\nnfx-ctl:x:1234:a,b\nbad\n";
        assert_eq!(gid_in(groups, "nfx-ctl"), Some(1234));
        assert_eq!(gid_in(groups, "wheel"), Some(10));
        assert_eq!(gid_in(groups, "nfx"), None);
        assert_eq!(gid_in(groups, ""), None);
        assert_eq!(group_id("1234").unwrap(), 1234);
        assert_eq!(group_id("root").unwrap(), 0);
        assert!(group_id("99999999999").is_err());
        assert!(group_id("no-such-group-here").is_err());
    }

    #[test]
    fn the_socket_has_a_directory_of_its_own() {
        let d = std::env::temp_dir().join(format!("nutflixd-apart-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let (state, keys) = (d.join("state"), d.join("state").join(KEYS_DIR));
        std::fs::create_dir_all(&keys).unwrap();
        let socket = |path: &Path, group: Option<u32>| Options {
            path: path.to_path_buf(),
            allow_uids: vec![],
            group,
            allow_shutdown: false,
        };
        let store = d.join("media").join("store");
        std::fs::create_dir_all(&store).unwrap();
        let apart = |at: &Path, group| apart(&socket(at, group), &keys, &state, &store);
        let e = apart(&keys.join("c.sock"), None).unwrap_err();
        assert!(e.to_string().contains("key directory"), "{e}");
        // The state directory, only with a group.
        apart(&state.join("c.sock"), None).unwrap();
        let e = apart(&state.join("c.sock"), Some(0)).unwrap_err();
        assert!(e.to_string().contains("state directory"), "{e}");
        // With a group, no directory above the state directory, the store or the key
        // directory either, however its path is spelled.
        std::os::unix::fs::symlink(d.join("media"), d.join("link")).unwrap();
        for above in [
            d.clone(),
            d.join("media"),
            d.join("state").join("..").join("media"),
            d.join("link"),
            store.clone(),
        ] {
            let e = apart(&above.join("c.sock"), Some(0)).unwrap_err();
            assert!(e.to_string().contains("above one of them"), "{e}");
            apart(&above.join("c.sock"), None).unwrap();
        }
        // A path not there yet is looked at from the nearest directory above it.
        let later = d.join("media").join("later").join("store");
        let media = std::fs::metadata(d.join("media")).unwrap();
        assert!(is_or_above((media.dev(), media.ino()), &later));
        assert!(!is_or_above((media.dev(), media.ino()), &keys));
        // A directory of its own, there or not yet.
        apart(&d.join("run").join("c.sock"), Some(0)).unwrap();
        std::fs::create_dir_all(d.join("run")).unwrap();
        apart(&d.join("run").join("c.sock"), Some(0)).unwrap();
        let _ = std::fs::remove_dir_all(&d);
    }
}
