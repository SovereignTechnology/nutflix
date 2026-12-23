//! The app's own node: a `nutflixd` the window starts, which keeps seeding after the window
//! closes (ADR 0113, "the app's own node").
//!
//! It is the `nutflixd` in this program's own directory, never one found on `PATH`. It starts in
//! its own process group with a fixed environment, its control socket, key and log in this
//! app's state directory (mode 0700), not in `$XDG_RUNTIME_DIR`, which logind empties at
//! logout while the node lives on. Stopping it is `shutdown` over its socket.

use std::collections::hash_map::RandomState;
use std::fs::{File, OpenOptions};
use std::hash::{BuildHasher as _, Hasher as _};
use std::io::Write as _;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::os::unix::fs::{
    DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _,
};
use std::os::unix::net::UnixDatagram;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, mpsc};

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

/// This app's directory, by name only: `$XDG_STATE_HOME/nutflix-manager`, else
/// `~/.local/state/nutflix-manager`. Nothing is made or checked here; [`prepare`] does that
/// once the own node is the one the window is for.
pub fn app_path() -> Result<PathBuf, String> {
    let base = match std::env::var_os("XDG_STATE_HOME").map(PathBuf::from) {
        Some(p) if p.is_absolute() => p,
        _ => match std::env::var_os("HOME").map(PathBuf::from) {
            Some(home) if home.is_absolute() => home.join(".local").join("state"),
            _ => return Err("neither XDG_STATE_HOME nor HOME names an absolute directory".into()),
        },
    };
    Ok(base.join("nutflix-manager"))
}

/// Make this app's directory `dir` if it is missing (and the directories above it), and
/// refuse it unless it is this user's and closed to everyone else. Each directory made is
/// synced into the one above it, so the setup and the node's key kept in `dir` are not lost
/// with it in a power cut.
pub fn prepare(dir: &Path) -> Result<(), String> {
    prepare_with(dir, &mut sync_dir)
}

/// [`prepare`], each directory synced by `sync`.
fn prepare_with(
    dir: &Path,
    sync: &mut dyn FnMut(&Path) -> Result<(), String>,
) -> Result<(), String> {
    if let Some(base) = dir.parent() {
        make_dirs(base, true, sync)?;
    }
    private_dir_with(dir, sync)
}

/// Make the storage folder `dir` if it is missing. One that is there only has to be a
/// directory: its parent is not synced, so a folder under a parent that can be searched
/// but not read still serves. The folders made on the way are synced as [`make_dirs`] does.
fn make_store(dir: &Path) -> Result<(), String> {
    make_dirs(dir, false, &mut sync_dir)
}

/// Make `dir` and each directory above it that is missing, as `create_dir_all` does, and
/// sync the directory each was made in, from the top down: a directory made is there after
/// a power cut only once the directory that names it is synced. With `sync_found`, the
/// directory found there first is synced into its own parent too: an earlier start may
/// have made it and failed to sync it, or not synced it yet. That is for the app's own
/// state, where the node's key lives. What is there must be a directory, or a symlink to
/// one; anything else, and any error but "not there", is refused.
fn make_dirs(
    dir: &Path,
    sync_found: bool,
    sync: &mut dyn FnMut(&Path) -> Result<(), String>,
) -> Result<(), String> {
    let mut missing = Vec::new();
    let mut found = None;
    let mut at = Some(dir);
    while let Some(d) = at.filter(|d| !d.as_os_str().is_empty()) {
        match std::fs::symlink_metadata(d) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                missing.push(d);
                at = d.parent();
            }
            Err(e) => return Err(format!("{}: {e}", d.display())),
            Ok(_) => {
                found = Some(d);
                break;
            }
        }
    }
    if let Some(d) = found {
        let m = std::fs::metadata(d).map_err(|e| format!("{}: {e}", d.display()))?;
        if !m.is_dir() {
            return Err(format!("{}: is not a directory", d.display()));
        }
        if let Some(parent) = d
            .parent()
            .filter(|p| sync_found && !p.as_os_str().is_empty())
        {
            sync(parent)?;
        }
    }
    for d in missing.into_iter().rev() {
        match std::fs::create_dir(d) {
            Ok(()) => {}
            // Made a moment ago by another start: synced here all the same.
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && d.is_dir() => {}
            Err(e) => return Err(format!("{}: {e}", d.display())),
        }
        if let Some(parent) = d.parent() {
            sync(parent)?;
        }
    }
    Ok(())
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

/// Keep `setup` for the next start (mode 0600). Each save writes a file of its own and
/// renames only that one, so two windows saving at once never put a half-written file in
/// place. It is done once the directory is synced too: a file synced is not yet a name
/// that survives a power cut.
pub fn save(app: &Path, setup: &Setup) -> Result<(), String> {
    let path = app.join("node.json");
    let body = serde_json::to_vec_pretty(setup).map_err(|e| e.to_string())?;
    let (tmp, mut f) = fresh_file(app, "node.json")?;
    let kept = f
        .write_all(&body)
        .and_then(|()| f.sync_all())
        .map_err(|e| format!("{}: {e}", tmp.display()))
        .and_then(|()| {
            std::fs::rename(&tmp, &path).map_err(|e| format!("{}: {e}", path.display()))
        });
    if kept.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    kept.and_then(|()| sync_dir(app))
}

/// Make what was named, renamed or removed in `dir` survive a power cut.
fn sync_dir(dir: &Path) -> Result<(), String> {
    File::open(dir)
        .and_then(|d| d.sync_all())
        .map_err(|e| format!("{}: {e}", dir.display()))
}

/// A name in `dir` for a file on its way to becoming `name`, used by no other save or start
/// in this process or another: `.<name>.<pid>-<random>.new`.
fn fresh_name(dir: &Path, name: &str) -> PathBuf {
    static CALLS: AtomicU64 = AtomicU64::new(0);
    let mut h = RandomState::new().build_hasher();
    h.write_u64(CALLS.fetch_add(1, Ordering::Relaxed));
    dir.join(format!(
        ".{name}.{}-{:016x}.new",
        std::process::id(),
        h.finish()
    ))
}

/// Set the open file's mode to 0600. The mode a file is made with is filtered by the umask (0400
/// leaves 0200, which its owner cannot read); set on the open file, it holds whatever the umask.
fn owner_only(f: &File) -> std::io::Result<()> {
    f.set_permissions(std::fs::Permissions::from_mode(0o600))
}

/// A new file of mode 0600 at a [`fresh_name`], opened for writing.
fn fresh_file(dir: &Path, name: &str) -> Result<(PathBuf, File), String> {
    let mut last = None;
    for _ in 0..4 {
        let tmp = fresh_name(dir, name);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .open(&tmp)
        {
            Ok(f) => {
                if let Err(e) = owner_only(&f) {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(format!("{}: {e}", tmp.display()));
                }
                return Ok((tmp, f));
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => last = Some(e),
            Err(e) => return Err(format!("{}: {e}", tmp.display())),
        }
    }
    Err(format!(
        "{}: {}",
        dir.display(),
        last.map_or_else(String::new, |e| e.to_string())
    ))
}

/// The own node's [`log`], made on the first start, opened to add to.
fn open_log(app: &Path) -> Result<File, String> {
    let made = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(log(app));
    made.and_then(|f| owner_only(&f).map(|()| f))
        .map_err(|e| format!("the node's log: {e}"))
}

/// The setup as the node will take it: relays it takes ([`check_relays`]) and a storage
/// folder named by an absolute path. It is checked before it is saved, so a setup the node
/// would refuse never takes the place of one it took.
pub fn check_setup(setup: &Setup) -> Result<(), String> {
    check_relays(&setup.relays)?;
    if !setup.store.is_absolute() {
        return Err("the storage folder must be an absolute path".into());
    }
    Ok(())
}

/// The relays as the node will take them: one to [`proto::limit::RELAYS`], each `wss://`
/// and no longer than [`proto::limit::URL`], with a host the node's URL parser takes and a
/// port, if one is given, of 1 to 65535. A relay the node would refuse at its start is
/// refused here, before it is saved.
pub fn check_relays(relays: &[String]) -> Result<(), String> {
    if relays.is_empty() {
        return Err("give at least one relay".into());
    }
    if relays.len() > proto::limit::RELAYS {
        return Err(format!("at most {} relays", proto::limit::RELAYS));
    }
    for r in relays {
        let ok = r.len() <= proto::limit::URL
            && !r.contains(['?', '#', '@', '\\'])
            && !r.chars().any(|c| c.is_whitespace() || c.is_control())
            && r.strip_prefix("wss://").is_some_and(|rest| {
                let authority = rest.split('/').next().unwrap_or("");
                host_and_port(authority)
            });
        if !ok {
            return Err(format!(
                "not a relay this node takes: {}",
                text::line(r, 60)
            ));
        }
    }
    Ok(())
}

/// `host[:port]` as a relay URL's authority, checked more strictly than the node's URL
/// parser checks it: a host name of ASCII letters, digits, `-` and `_` in dot-separated
/// labels, an IPv4 address in four decimal parts, or an IPv6 address in brackets; a port of
/// decimal digits only, 1 to 65535.
fn host_and_port(authority: &str) -> bool {
    let (host, port) = match authority.strip_prefix('[') {
        Some(v6) => match v6.split_once(']') {
            Some((ip, rest)) if ip.parse::<Ipv6Addr>().is_ok() => match rest {
                "" => return true,
                rest => match rest.strip_prefix(':') {
                    Some(port) => (None, Some(port)),
                    None => return false,
                },
            },
            _ => return false,
        },
        None => match authority.split_once(':') {
            Some((host, port)) => (Some(host), Some(port)),
            None => (Some(authority), None),
        },
    };
    let port_ok = port.is_none_or(|p| {
        !p.is_empty()
            && p.bytes().all(|b| b.is_ascii_digit())
            && p.parse::<u16>().is_ok_and(|n| n > 0)
    });
    port_ok && host.is_none_or(host_name)
}

/// A host name or an IPv4 address as the node's URL parser takes it. A name whose last
/// label is a number is read there as an IPv4 address, so such a name must be one.
fn host_name(host: &str) -> bool {
    let labels = host.strip_suffix('.').unwrap_or(host);
    if labels.is_empty() {
        return false;
    }
    let last = labels.rsplit('.').next().unwrap_or("");
    let numeric = last.bytes().all(|b| b.is_ascii_digit())
        || last.starts_with("0x")
        || last.starts_with("0X");
    if numeric {
        return host.parse::<Ipv4Addr>().is_ok();
    }
    labels.split('.').all(|l| {
        !l.is_empty()
            && l.len() <= 63
            && l.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    })
}

/// Whether a node listens on `socket`, and did not leave the file behind as it died. A datagram
/// socket cannot be connected to it, so the kernel answers this and the node notices nothing.
pub fn listens(socket: &Path) -> bool {
    UnixDatagram::unbound()
        .and_then(|probe| probe.connect(socket))
        .is_err_and(|e| e.raw_os_error() == Some(rustix::io::Errno::PROTOTYPE.raw_os_error()))
}

/// A variable from [`REFUSED_ENV`] that is set, if one is.
pub fn refused_env() -> Option<&'static str> {
    REFUSED_ENV
        .into_iter()
        .find(|v| std::env::var_os(v).is_some())
}

/// The program `name` in this program's own directory. Refused unless it is a regular file
/// (not a symlink) owned by root or this user that neither group nor others can write, in a
/// directory that neither group nor others can write either.
pub fn sibling(name: &str) -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| format!("this program's path: {e}"))?;
    let dir = exe
        .parent()
        .ok_or_else(|| "this program's directory is unknown".to_owned())?;
    let program = dir.join(name);
    let me = rustix::process::geteuid().as_raw();
    let trusted = |m: &std::fs::Metadata| (m.uid() == 0 || m.uid() == me) && m.mode() & 0o022 == 0;
    let d = std::fs::symlink_metadata(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    if !d.is_dir() || !trusted(&d) {
        return Err(format!(
            "{}: this program's directory must be root's or yours and closed to writes by others",
            dir.display()
        ));
    }
    let f = std::fs::symlink_metadata(&program).map_err(|_| {
        format!(
            "there is no {name} beside this program in {}",
            dir.display()
        )
    })?;
    if !f.is_file() || !trusted(&f) || f.mode() & 0o100 == 0 {
        return Err(format!(
            "{}: must be an executable file (not a symlink), root's or yours, that others cannot write",
            program.display()
        ));
    }
    Ok(program)
}

/// A node this window started, and how it ended, once it has. Dropping it leaves the node
/// running: nothing here ever stops it.
#[derive(Debug, Clone, Default)]
pub struct Launched(Arc<OnceLock<String>>);

impl Launched {
    /// How the node ended, in the system's words (`exit status: 1`), once it has.
    pub fn ended(&self) -> Option<&str> {
        self.0.get().map(String::as_str)
    }
}

/// Start the own node with `setup`: make its key on the first start, then run it in the
/// background. It is not waited for: the window attaches to its socket once it is up, and
/// learns from the [`Launched`] if it ended before that. `wake` is called when it ends.
pub fn start(
    app: &Path,
    setup: &Setup,
    wake: impl Fn() + Send + 'static,
) -> Result<Launched, String> {
    if let Some(var) = refused_env() {
        return Err(format!(
            "{var} is set, and the node would start without it: start nutflixd under that wrapper yourself and attach with --socket"
        ));
    }
    check_setup(setup)?;
    let nutflixd = sibling("nutflixd")?;
    private_dir(&app.join("run"))?;
    private_dir(&app.join("node"))?;
    make_store(&setup.store)?;

    let key = app.join("node.key");
    install_key(&key, |new| {
        let made = fixed_env(Command::new(&nutflixd))
            .arg("key")
            .arg("new")
            .arg(new)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|e| format!("{}: {e}", nutflixd.display()))?;
        if made.success() {
            Ok(())
        } else {
            Err("nutflixd could not make the node's key".into())
        }
    })?;

    let log = open_log(app)?;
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
    launch(cmd, wake)
}

/// The key at `key`, made on the first start: `make` writes a new key to a path that does
/// not exist yet, a fresh name beside `key`. Only a key made whole is linked into place, and
/// never over one that is there; whatever a failed `make` left is removed, so the next start
/// makes the key again. A key that is there is kept. Either way the key's directory is
/// synced before the node may use the key, so the name `key` survives a power cut and the
/// next start finds the same key, not none: also when the key is one another start linked
/// a moment ago and may not have synced yet.
pub fn install_key(
    key: &Path,
    make: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<(), String> {
    let (Some(dir), Some(name)) = (key.parent(), key.file_name()) else {
        return Err(format!("{}: not a file's path", key.display()));
    };
    if std::fs::symlink_metadata(key).is_ok() {
        return sync_dir(dir);
    }
    let new = fresh_name(dir, &name.to_string_lossy());
    let made = make(&new).and_then(|()| match std::fs::hard_link(&new, key) {
        Ok(()) => Ok(()),
        // Another start put one there meanwhile: that one is kept.
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(format!("{}: {e}", key.display())),
    });
    let _ = std::fs::remove_file(&new);
    made.and_then(|()| sync_dir(dir))
}

/// Run `cmd` in the background. A thread made first starts it and waits for it to end, so
/// a node is never started that nothing waits for: when the thread cannot be made, nothing
/// is started. When the node ends, the [`Launched`] says how and `wake` is called. Once the
/// window is gone the node is init's, and keeps running.
pub fn launch(mut cmd: Command, wake: impl Fn() + Send + 'static) -> Result<Launched, String> {
    let program = PathBuf::from(cmd.get_program());
    let launched = Launched::default();
    let ended = launched.0.clone();
    let (started, outcome) = mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("node-reaper".into())
        .spawn(move || {
            let mut child = match cmd.spawn() {
                Ok(child) => {
                    let _ = started.send(Ok(()));
                    child
                }
                Err(e) => {
                    let _ = started.send(Err(e));
                    return;
                }
            };
            let how = match child.wait() {
                Ok(status) => status.to_string(),
                Err(e) => format!("not known: {e}"),
            };
            let _ = ended.set(how);
            wake();
        })
        .map_err(|e| format!("a thread to watch the node: {e}"))?;
    match outcome.recv() {
        Ok(Ok(())) => Ok(launched),
        Ok(Err(e)) => Err(format!("{}: {e}", program.display())),
        Err(_) => Err(format!("{}: it did not start", program.display())),
    }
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
/// open to group or others. The node checks its socket's directory the same way. The
/// directory above it is then synced, so `dir` survives a power cut: also when another
/// start made it a moment ago and has not synced it yet.
pub fn private_dir(dir: &Path) -> Result<(), String> {
    private_dir_with(dir, &mut sync_dir)
}

/// [`private_dir`], the directory above it synced by `sync`.
fn private_dir_with(
    dir: &Path,
    sync: &mut dyn FnMut(&Path) -> Result<(), String>,
) -> Result<(), String> {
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
    dir.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map_or(Ok(()), sync)
}

#[cfg(test)]
mod tests {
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
            assert!(start(&app, &setup, || {}).unwrap_err().contains("absolute"));
        }
        assert!(!app.join("run").exists());
    }

    #[test]
    fn a_relay_the_node_s_url_parser_refuses_is_refused_here() {
        let ok = |r: &str| check_relays(&[r.to_owned()]);
        for good in [
            "wss://relay.example:443",
            "wss://relay.example:1/nfx",
            "wss://relay.example./x",
            "wss://203.0.113.7",
            "wss://203.0.113.7:7777",
            "wss://[2001:db8::1]",
            "wss://[2001:db8::1]:443/nfx",
            "wss://relay_1.example",
        ] {
            assert!(ok(good).is_ok(), "{good}");
        }
        for bad in [
            "wss://relay.example:65536",
            "wss://relay.example:99999999",
            "wss://relay.example:0",
            "wss://relay.example:abc",
            "wss://relay.example:+443",
            "wss://relay.example:",
            "wss://relay.example:443:1",
            "wss://:443",
            "wss:///nfx",
            "wss://[2001:db8::1",
            "wss://[relay.example]",
            "wss://[2001:db8::1]x",
            "wss://203.0.113.256",
            "wss://relay.123",
            "wss://relay.0x1f",
            "wss://re..lay.example",
            "wss://relay%2eexample",
            "wss://relay.example\\x",
            "wss://r\u{e9}lay.example",
            "wss://relay.example/\u{7}",
        ] {
            assert!(ok(bad).is_err(), "{bad}");
        }
    }

    /// The umask is the whole process's, so this runs itself again, alone, to change it. Under
    /// one that takes the owner's read, write or both, the setup and the log are 0600 all the
    /// same, and the setup is read back.
    #[test]
    fn the_setup_and_the_log_are_their_owner_s_alone_under_any_umask() {
        const NAME: &str =
            "node::tests::the_setup_and_the_log_are_their_owner_s_alone_under_any_umask";
        const ALONE: &str = "NUTFLIX_MANAGER_TEST_ALONE";
        if std::env::var_os(ALONE).is_none_or(|t| t != NAME) {
            let run = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--test-threads=1"])
                .env(ALONE, NAME)
                .output()
                .unwrap();
            let (out, err) = (
                String::from_utf8_lossy(&run.stdout),
                String::from_utf8_lossy(&run.stderr),
            );
            // Passed, and ran: a name that matched no test would pass too.
            assert!(
                run.status.success() && out.contains(" 1 passed"),
                "{out}\n{err}"
            );
            return;
        }
        let dir = scratch("umask");
        let mode = |p: PathBuf| std::fs::metadata(p).unwrap().mode() & 0o777;
        for umask in [0o022, 0o400, 0o200, 0o600, 0o777] {
            let app = dir.join(format!("app-{umask:o}"));
            private_dir(&app).unwrap();
            let before = rustix::process::umask(rustix::fs::Mode::from_raw_mode(umask));
            let setup = Setup {
                store: "/srv/videos".into(),
                relays: vec!["wss://relay.example".into()],
            };
            save(&app, &setup).unwrap();
            assert_eq!(load(&app), Some(setup), "{umask:o}");
            assert_eq!(mode(app.join("node.json")), 0o600, "{umask:o}");
            // Made, and opened again by the next start.
            for line in ["one\n", "two\n"] {
                open_log(&app).unwrap().write_all(line.as_bytes()).unwrap();
            }
            assert_eq!(mode(log(&app)), 0o600, "{umask:o}");
            assert_eq!(std::fs::read(log(&app)).unwrap(), b"one\ntwo\n");
            rustix::process::umask(before);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn saves_at_once_each_write_their_own_file() {
        let app = scratch("saves");
        private_dir(&app.join("app")).unwrap();
        let app = app.join("app");
        // What an older window left at the name saves used to share is not touched.
        std::fs::write(app.join("node.json.new"), b"").unwrap();
        let saves: Vec<_> = (0..8)
            .map(|i| {
                let app = app.clone();
                std::thread::spawn(move || {
                    let setup = Setup {
                        store: format!("/srv/videos-{i}").into(),
                        relays: vec!["wss://relay.example".into()],
                    };
                    save(&app, &setup)
                })
            })
            .collect();
        for s in saves {
            s.join().unwrap().unwrap();
        }
        // The setup kept is one of them, whole.
        let kept = load(&app).unwrap();
        assert!(
            kept.store.to_string_lossy().starts_with("/srv/videos-"),
            "{kept:?}"
        );
        let mut left: Vec<_> = std::fs::read_dir(&app)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, ["node.json", "node.json.new"]);
    }

    #[test]
    fn a_key_is_put_in_place_only_when_it_was_made_whole() {
        let app = scratch("key");
        let key = app.join("node.key");
        // The first try fails part way through writing: nothing is left, at either name.
        let failed = install_key(&key, |new| {
            std::fs::write(new, b"12").unwrap();
            Err("disk full".into())
        });
        assert_eq!(failed.unwrap_err(), "disk full");
        assert!(std::fs::symlink_metadata(&key).is_err());
        assert_eq!(std::fs::read_dir(&app).unwrap().count(), 0);
        // So the next start makes it again.
        install_key(&key, |new| {
            assert!(!new.exists() && new.parent() == key.parent());
            std::fs::write(new, b"made\n").map_err(|e| e.to_string())
        })
        .unwrap();
        assert_eq!(std::fs::read(&key).unwrap(), b"made\n");
        // A key that is there is kept, and nothing is made.
        install_key(&key, |_| panic!("made again")).unwrap();
        assert_eq!(std::fs::read(&key).unwrap(), b"made\n");
        assert_eq!(std::fs::read_dir(&app).unwrap().count(), 1);
    }

    #[test]
    fn each_directory_made_on_the_way_is_synced_into_the_one_above_it() {
        let root = scratch("made");
        let app = root.join("a").join("b").join("app");
        let mut synced = Vec::new();
        prepare_with(&app, &mut |d: &Path| {
            synced.push(d.to_owned());
            sync_dir(d)
        })
        .unwrap();
        // From the top down, the app's own directory last; first the directory found
        // there, into its parent.
        let top = root.parent().unwrap().to_owned();
        let (a, b) = (root.join("a"), root.join("a").join("b"));
        assert_eq!(synced, [top.clone(), root.clone(), a.clone(), b.clone()]);
        let mode = std::fs::metadata(&app).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        // Once they are there, the directory above the app's and the app's own are synced
        // again, each into its parent.
        synced.clear();
        prepare_with(&app, &mut |d: &Path| {
            synced.push(d.to_owned());
            Ok(())
        })
        .unwrap();
        assert_eq!(synced, [a.clone(), b.clone()]);
        // So is a storage folder made on the way; the one found there is not synced into
        // its parent, since no key lives under it.
        synced.clear();
        let store = root.join("s").join("t");
        make_dirs(&store, false, &mut |d: &Path| {
            synced.push(d.to_owned());
            Ok(())
        })
        .unwrap();
        assert!(store.is_dir());
        assert_eq!(synced, [root.clone(), root.join("s")]);
        // A sync that fails is the failure, and names the directory.
        let e = prepare_with(&root.join("c").join("app"), &mut |d: &Path| {
            Err(format!("{}: refused", d.display()))
        })
        .unwrap_err();
        assert_eq!(e, format!("{}: refused", top.display()));
    }

    #[test]
    fn a_directory_whose_sync_failed_is_synced_on_the_next_start() {
        let root = scratch("retry");
        let app = root.join("a").join("app");
        // The first start makes `a`, and the sync that names it fails.
        let mut refused = false;
        let e = prepare_with(&app, &mut |d: &Path| {
            if d == root && !refused {
                refused = true;
                return Err(format!("{}: refused", d.display()));
            }
            Ok(())
        })
        .unwrap_err();
        assert_eq!(e, format!("{}: refused", root.display()));
        assert!(root.join("a").is_dir() && !app.exists());
        // The next finds `a` there and syncs it into its parent all the same.
        let mut synced = Vec::new();
        prepare_with(&app, &mut |d: &Path| {
            synced.push(d.to_owned());
            Ok(())
        })
        .unwrap();
        assert_eq!(synced, [root.clone(), root.join("a")]);
    }

    #[test]
    fn a_storage_folder_must_be_a_directory_or_a_link_to_one() {
        let root = scratch("store");
        let mut ok = |_: &Path| -> Result<(), String> { Ok(()) };
        let file = root.join("file");
        std::fs::write(&file, b"").unwrap();
        for bad in [file.clone(), file.join("videos")] {
            let e = make_dirs(&bad, false, &mut ok).unwrap_err();
            assert!(e.starts_with(&file.display().to_string()), "{e}");
            assert!(e.to_lowercase().contains("not a directory"), "{e}");
        }
        let real = root.join("real");
        std::fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, root.join("link")).unwrap();
        make_dirs(&root.join("link"), false, &mut ok).unwrap();
        make_dirs(&root.join("link").join("videos"), false, &mut ok).unwrap();
        assert!(real.join("videos").is_dir());
        // A link to nothing is not a directory there.
        std::os::unix::fs::symlink(root.join("nowhere"), root.join("dangling")).unwrap();
        let e = make_dirs(&root.join("dangling"), false, &mut ok).unwrap_err();
        assert!(
            e.starts_with(&root.join("dangling").display().to_string()),
            "{e}"
        );
        assert!(!root.join("nowhere").exists());
        // A path that cannot be looked at is refused, not taken to be there (root sees
        // through permissions, so this part needs another user).
        if rustix::process::geteuid().as_raw() != 0 {
            let shut = root.join("shut");
            std::fs::create_dir(&shut).unwrap();
            std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o000)).unwrap();
            let e = make_dirs(&shut.join("x").join("y"), false, &mut ok).unwrap_err();
            std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o700)).unwrap();
            assert!(
                e.starts_with(&shut.join("x").join("y").display().to_string()),
                "{e}"
            );
            assert!(!shut.join("x").exists());
        }
    }

    #[test]
    fn a_storage_folder_that_is_there_asks_nothing_of_the_one_above_it() {
        let root = scratch("store-parent");
        let parent = root.join("p");
        let store = parent.join("videos");
        std::fs::create_dir_all(&store).unwrap();
        // A folder already there is only looked at: nothing is synced.
        let mut synced = Vec::new();
        make_dirs(&store, false, &mut |d: &Path| {
            synced.push(d.to_owned());
            Ok(())
        })
        .unwrap();
        assert!(synced.is_empty(), "{synced:?}");
        // So it serves under a parent that can be searched but not read, which the app's
        // own state, synced into its parent, would not (root reads through permissions,
        // so this part needs another user).
        if rustix::process::geteuid().as_raw() != 0 {
            std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o111)).unwrap();
            let store_ok = make_store(&store);
            let state_err = make_dirs(&store, true, &mut sync_dir);
            std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700)).unwrap();
            store_ok.unwrap();
            let e = state_err.unwrap_err();
            assert!(e.starts_with(&parent.display().to_string()), "{e}");
        }
    }

    #[test]
    fn a_setup_the_node_would_refuse_is_refused_before_it_is_saved() {
        let relays = vec!["wss://relay.example".to_owned()];
        let setup = |store: &str| Setup {
            store: store.into(),
            relays: relays.clone(),
        };
        assert!(check_setup(&setup("/srv/videos")).is_ok());
        let e = check_setup(&setup("relative")).unwrap_err();
        assert!(e.contains("absolute"), "{e}");
        let bad = Setup {
            relays: vec!["ws://relay.example".into()],
            ..setup("/srv/videos")
        };
        assert!(check_setup(&bad).is_err());
    }

    #[test]
    fn a_directory_is_synced_or_the_failure_says_which() {
        let app = scratch("sync");
        sync_dir(&app).unwrap();
        let gone = app.join("gone");
        let e = sync_dir(&gone).unwrap_err();
        assert!(e.starts_with(&gone.display().to_string()), "{e}");
    }

    #[test]
    fn a_key_made_by_another_start_meanwhile_is_kept() {
        let app = scratch("key-race");
        let key = app.join("node.key");
        install_key(&key, |new| {
            std::fs::write(&key, b"theirs\n").unwrap();
            std::fs::write(new, b"ours\n").map_err(|e| e.to_string())
        })
        .unwrap();
        assert_eq!(std::fs::read(&key).unwrap(), b"theirs\n");
        assert_eq!(std::fs::read_dir(&app).unwrap().count(), 1);
    }

    fn ended(l: &Launched) -> String {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < until {
            if let Some(how) = l.ended() {
                return how.to_owned();
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("it did not end");
    }

    #[test]
    fn a_node_that_ends_says_how_and_wakes_the_window() {
        let woken = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let w = woken.clone();
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "exit 3"]);
        let launched = launch(cmd, move || w.store(true, Ordering::SeqCst)).unwrap();
        assert_eq!(ended(&launched), "exit status: 3");
        // The wake comes right after the outcome is set.
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !woken.load(Ordering::SeqCst) && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(woken.load(Ordering::SeqCst));

        // One that cannot start is an error, and there is nothing to wait for.
        let missing = scratch("launch").join("no-such-nutflixd");
        let e = launch(Command::new(&missing), || {}).unwrap_err();
        assert!(e.starts_with(&missing.display().to_string()), "{e}");
    }

    /// It tells a node that listens from the socket file of one that died, and the node hears
    /// nothing of it.
    #[test]
    fn a_node_is_there_while_it_listens_and_is_not_told() {
        let dir = std::env::temp_dir().join(format!("nutflix-node-there-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("control.sock");
        assert!(!listens(&path), "no file");
        let node = std::os::unix::net::UnixListener::bind(&path).unwrap();
        node.set_nonblocking(true).unwrap();
        assert!(listens(&path));
        let heard = node.accept().unwrap_err().kind();
        assert_eq!(heard, std::io::ErrorKind::WouldBlock);
        drop(node);
        assert!(path.exists());
        // A program another test starts at this moment holds a copy until it runs.
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while listens(&path) && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(!listens(&path), "left behind");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
