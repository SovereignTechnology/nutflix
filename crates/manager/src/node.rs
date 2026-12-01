//! The app's own node: a `nutflixd` the window starts, which keeps seeding after the window
//! closes (ADR 0113, "the app's own node").
//!
//! It is the `nutflixd` in this program's own directory, never one found on `PATH`. It starts in
//! its own process group with a fixed environment, its control socket, key and log in this
//! app's state directory (mode 0700), not in `$XDG_RUNTIME_DIR`, which logind empties at
//! logout while the node lives on. Stopping it is `shutdown` over its socket.

use std::fs::OpenOptions;
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};

use crate::proto;
use crate::text;

/// What the node is started with, asked for once and kept in `node.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Setup {
    /// Where its videos are kept.
    pub store: PathBuf,
    /// Its Nostr relays (`wss://`).
    pub relays: Vec<String>,
}

/// The variables that change what a program loads or where it connects. With any of them
/// set, a trimmed environment would quietly drop it (torsocks works by `LD_PRELOAD`), so the
/// window does not start the node: run `nutflixd` under that wrapper and attach to it.
pub const REFUSED_ENV: [&str; 9] = [
    "LD_PRELOAD",
    "LD_AUDIT",
    "LD_LIBRARY_PATH",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
];

/// This app's directory: `$XDG_STATE_HOME/nutflix-manager`, else `~/.local/state/nutflix-manager`.
/// Made if missing, and refused unless it is this user's and closed to everyone else.
pub fn app_dir() -> Result<PathBuf, String> {
    let base = match std::env::var_os("XDG_STATE_HOME").map(PathBuf::from) {
        Some(p) if p.is_absolute() => p,
        _ => match std::env::var_os("HOME").map(PathBuf::from) {
            Some(home) if home.is_absolute() => home.join(".local").join("state"),
            _ => return Err("neither XDG_STATE_HOME nor HOME names an absolute directory".into()),
        },
    };
    std::fs::create_dir_all(&base).map_err(|e| format!("{}: {e}", base.display()))?;
    let dir = base.join("nutflix-manager");
    private_dir(&dir)?;
    Ok(dir)
}

/// The own node's control socket.
pub fn socket(app: &Path) -> PathBuf {
    app.join("run").join("control.sock")
}

/// The own node's log: its stderr, mode 0600.
pub fn log(app: &Path) -> PathBuf {
    app.join("node.log")
}

/// The setup saved by an earlier start, if any.
pub fn load(app: &Path) -> Option<Setup> {
    let bytes = std::fs::read(app.join("node.json")).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Keep `setup` for the next start (mode 0600).
pub fn save(app: &Path, setup: &Setup) -> Result<(), String> {
    let path = app.join("node.json");
    let tmp = app.join("node.json.new");
    let body = serde_json::to_vec_pretty(setup).map_err(|e| e.to_string())?;
    let _ = std::fs::remove_file(&tmp);
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(&tmp)
        .map_err(|e| format!("{}: {e}", tmp.display()))?;
    f.write_all(&body)
        .and_then(|()| f.sync_all())
        .map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("{}: {e}", path.display()))
}

/// The relays as the node will take them: one to [`proto::limit::RELAYS`], each `wss://`
/// and no longer than [`proto::limit::URL`].
pub fn check_relays(relays: &[String]) -> Result<(), String> {
    if relays.is_empty() {
        return Err("give at least one relay".into());
    }
    if relays.len() > proto::limit::RELAYS {
        return Err(format!("at most {} relays", proto::limit::RELAYS));
    }
    for r in relays {
        let rest = r.strip_prefix("wss://").unwrap_or("");
        if rest.is_empty()
            || r.len() > proto::limit::URL
            || r.contains(['?', '#', '@'])
            || r.chars().any(char::is_whitespace)
        {
            return Err(format!(
                "not a relay this node takes: {}",
                text::line(r, 60)
            ));
        }
    }
    Ok(())
}

/// A variable from [`REFUSED_ENV`] that is set, if one is.
pub fn refused_env() -> Option<&'static str> {
    REFUSED_ENV
        .into_iter()
        .find(|v| std::env::var_os(v).is_some())
}

/// The `nutflixd` in this program's own directory. Refused unless it is a regular file (not a
/// symlink) owned by root or this user that neither group nor others can write, in a
/// directory that neither group nor others can write either.
pub fn sibling() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| format!("this program's path: {e}"))?;
    let dir = exe
        .parent()
        .ok_or_else(|| "this program's directory is unknown".to_owned())?;
    let nutflixd = dir.join("nutflixd");
    let me = rustix::process::geteuid().as_raw();
    let trusted = |m: &std::fs::Metadata| (m.uid() == 0 || m.uid() == me) && m.mode() & 0o022 == 0;
    let d = std::fs::symlink_metadata(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    if !d.is_dir() || !trusted(&d) {
        return Err(format!(
            "{}: this program's directory must be root's or yours and closed to writes by others",
            dir.display()
        ));
    }
    let f = std::fs::symlink_metadata(&nutflixd).map_err(|_| {
        format!(
            "there is no nutflixd beside this program in {}",
            dir.display()
        )
    })?;
    if !f.is_file() || !trusted(&f) || f.mode() & 0o100 == 0 {
        return Err(format!(
            "{}: must be an executable file (not a symlink), root's or yours, that others cannot write",
            nutflixd.display()
        ));
    }
    Ok(nutflixd)
}

/// Start the own node with `setup`: make its key on the first start, then run it in the
/// background. It is not waited for: the window attaches to its socket once it is up.
pub fn start(app: &Path, setup: &Setup) -> Result<(), String> {
    if let Some(var) = refused_env() {
        return Err(format!(
            "{var} is set, and the node would start without it: start nutflixd under that wrapper yourself and attach with --socket"
        ));
    }
    check_relays(&setup.relays)?;
    if !setup.store.is_absolute() {
        return Err("the storage folder must be an absolute path".into());
    }
    let nutflixd = sibling()?;
    private_dir(&app.join("run"))?;
    private_dir(&app.join("node"))?;
    std::fs::create_dir_all(&setup.store).map_err(|e| format!("{}: {e}", setup.store.display()))?;

    let key = app.join("node.key");
    if std::fs::symlink_metadata(&key).is_err() {
        let made = fixed_env(Command::new(&nutflixd))
            .arg("key")
            .arg("new")
            .arg(&key)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|e| format!("{}: {e}", nutflixd.display()))?;
        if !made.success() {
            return Err("nutflixd could not make the node's key".into());
        }
    }

    let log = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(log(app))
        .map_err(|e| format!("the node's log: {e}"))?;
    let mut cmd = fixed_env(Command::new(&nutflixd));
    cmd.arg("run")
        .arg("--key")
        .arg(&key)
        .arg("--store")
        .arg(&setup.store)
        .arg("--state")
        .arg(app.join("node"));
    for relay in &setup.relays {
        cmd.arg("--relay").arg(relay);
    }
    cmd.arg("--control")
        .arg(socket(app))
        .arg("--control-allow-shutdown")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log)
        // Its own group: a Ctrl-C in the window's terminal does not reach it.
        .process_group(0);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("{}: {e}", nutflixd.display()))?;
    // Reap it if it ends while the window is open; once the window is gone it is init's.
    std::thread::Builder::new()
        .name("node-reaper".into())
        .spawn(move || {
            let _ = child.wait();
        })
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// `cmd` with the environment emptied but for what a node needs: `HOME`, the locale, and a
/// `PATH` of the system's directories only.
fn fixed_env(mut cmd: Command) -> Command {
    cmd.env_clear().env("PATH", "/usr/local/bin:/usr/bin:/bin");
    for var in ["HOME", "LANG", "LC_ALL"] {
        if let Some(v) = std::env::var_os(var) {
            cmd.env(var, v);
        }
    }
    cmd
}

/// Make `dir` a directory of mode 0700 that this user owns, if it is not there (its parent
/// must exist), and refuse it otherwise: a symlink, not a directory, another user's, or
/// open to group or others. The node checks its socket's directory the same way.
pub fn private_dir(dir: &Path) -> Result<(), String> {
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(format!("{}: {e}", dir.display())),
    }
    let refuse = |why: &str| Err(format!("{}: {why}", dir.display()));
    let m = std::fs::symlink_metadata(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    if !m.is_dir() {
        return refuse("is not a directory (a symlink is refused)");
    }
    if m.uid() != rustix::process::geteuid().as_raw() {
        return refuse("belongs to another user");
    }
    if m.mode() & 0o077 != 0 {
        return refuse("is open to group or others; chmod 700 it");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "nutflix-manager-node-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn relays_are_checked_as_the_node_checks_them() {
        let ok = |v: &[&str]| check_relays(&v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>());
        assert!(ok(&["wss://relay.example", "wss://relay.example/nfx"]).is_ok());
        for bad in [
            "ws://relay.example",
            "https://x",
            "wss://",
            "wss://a@b",
            "wss://a?b",
            "wss://a#b",
            "wss://a b",
        ] {
            assert!(ok(&[bad]).is_err(), "{bad}");
        }
        assert!(ok(&[]).is_err());
        assert!(ok(&["wss://r"; 17]).is_err());
        let long = format!("wss://{}", "r".repeat(proto::limit::URL));
        assert!(ok(&[&long]).is_err());
        // What is shown of a refused relay is clean.
        let e = ok(&["ws://evil\u{202e}.example"]).unwrap_err();
        assert!(!e.contains('\u{202e}'), "{e}");
    }

    #[test]
    fn the_setup_is_kept_private_and_read_back() {
        let app = scratch("setup");
        private_dir(&app.join("app")).unwrap();
        let app = app.join("app");
        assert_eq!(load(&app), None);
        let setup = Setup {
            store: "/srv/videos".into(),
            relays: vec!["wss://relay.example".into()],
        };
        save(&app, &setup).unwrap();
        save(&app, &setup).unwrap();
        assert_eq!(load(&app), Some(setup));
        let mode = std::fs::metadata(app.join("node.json"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn a_directory_others_can_reach_is_refused() {
        let d = scratch("private");
        let open = d.join("open");
        std::fs::create_dir(&open).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            private_dir(&open)
                .unwrap_err()
                .contains("open to group or others")
        );
        let real = d.join("real");
        private_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, d.join("link")).unwrap();
        assert!(
            private_dir(&d.join("link"))
                .unwrap_err()
                .contains("symlink is refused")
        );
    }

    #[test]
    fn the_node_is_never_started_without_a_wrapper_it_would_lose() {
        // The list holds what changes loading and connecting, nothing else.
        assert!(REFUSED_ENV.contains(&"LD_PRELOAD") && REFUSED_ENV.contains(&"https_proxy"));
        let app = scratch("start");
        let setup = Setup {
            store: "relative".into(),
            relays: vec!["wss://relay.example".into()],
        };
        // A relative store is refused before anything is made or run.
        if refused_env().is_none() {
            assert!(start(&app, &setup).unwrap_err().contains("absolute"));
        }
        assert!(!app.join("run").exists());
    }
}
