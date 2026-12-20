//! `nutflixd run --control`: the control socket, served beside the node it manages
//! (`docs/nfx/control.md` §1).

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
}

impl Served {
    /// Bind the socket, then start the node on `base` and its settings file, then serve.
    /// A second node on the same socket stops at the bind, before it touches the store.
    pub async fn start(base: Config, options: ControlOptions) -> Result<Self> {
        let state = handler::state_dir(&base);
        std::fs::create_dir_all(&state)?;
        // Made now, so that the socket's directory is compared with it as it is.
        let keys = state.join(KEYS_DIR);
        KeyDir::open(&keys)?;
        apart(&options.socket, &keys, &state)?;
        let listener = Listener::bind(options.socket)?;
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
        })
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

    /// Stop serving: wait at most [`DRAIN`] for the requests running, then stop the node. An
    /// error when the node had stopped for want of settings it could start on.
    pub async fn shutdown(mut self) -> Result<()> {
        self.stop.send_replace(true);
        if tokio::time::timeout(DRAIN, &mut self.serving)
            .await
            .is_err()
        {
            crate::status!("control: requests still running at the stop were cut off");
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

/// Refuse a control socket in the key directory, and, with a group, in the state directory:
/// its members may pass through the socket's directory to any name in it they know.
fn apart(socket: &Options, keys: &Path, state: &Path) -> Result<()> {
    let Some(dir) = socket.path.parent() else {
        return Ok(());
    };
    let Ok(here) = std::fs::metadata(dir) else {
        // Not there yet: made by the bind, so none of these.
        return Ok(());
    };
    let same = |other: &Path| {
        std::fs::metadata(other).is_ok_and(|m| (m.dev(), m.ino()) == (here.dev(), here.ino()))
    };
    if same(keys) {
        return Err(Error::Config(format!(
            "--control {}: the socket's directory is the key directory; give it one of its own",
            socket.path.display()
        )));
    }
    if socket.group.is_some() && same(state) {
        return Err(Error::Config(format!(
            "--control {}: a socket given to a group must not be in the node's state \
             directory; give it one of its own",
            socket.path.display()
        )));
    }
    Ok(())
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
        let e = apart(&socket(&keys.join("c.sock"), None), &keys, &state).unwrap_err();
        assert!(e.to_string().contains("key directory"), "{e}");
        // The state directory, only with a group.
        apart(&socket(&state.join("c.sock"), None), &keys, &state).unwrap();
        let e = apart(&socket(&state.join("c.sock"), Some(0)), &keys, &state).unwrap_err();
        assert!(e.to_string().contains("state directory"), "{e}");
        // A directory of its own, there or not yet.
        apart(
            &socket(&d.join("run").join("c.sock"), Some(0)),
            &keys,
            &state,
        )
        .unwrap();
        std::fs::create_dir_all(d.join("run")).unwrap();
        apart(
            &socket(&d.join("run").join("c.sock"), Some(0)),
            &keys,
            &state,
        )
        .unwrap();
    }
}
