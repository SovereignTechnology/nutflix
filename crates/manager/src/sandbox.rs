//! The window's own file and network sandbox (Landlock; ADR 0113, decision 10).
//!
//! A window that shows a node reads what strangers wrote. Before it connects to the node or to
//! the display it gives up, for good, all it does not need: from then on it reads the system's
//! files and none of its user's, writes nothing, starts no program, and reaches the node's
//! socket and the display's alone. How much of that holds depends on the kernel, and the
//! Overview says it ([`Sandbox::describe`]).

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use landlock::{
    ABI, Access as _, AccessFs, AccessNet, BitFlags, LandlockStatus, Ruleset, RulesetAttr as _,
    RulesetCreatedAttr as _, RulesetError, RulesetStatus, Scope, path_beneath_rules,
};

/// The newest version of Landlock whose rights are asked for. An older kernel gives what it has.
const NEWEST: ABI = ABI::V10;

/// Whether other programs' sockets are closed to it. Not with a screen reader's support built
/// in: that needs the session bus, over which every program of the user's can be reached.
const NO_OTHER_SOCKETS: bool = !cfg!(feature = "a11y");

/// What the libraries that draw the window read: themselves and their data (`/usr`; the others
/// are where they are on a system that keeps them apart), what they are told in `/etc`, and
/// which graphics card there is. Nothing here is for the user to write.
const READ: [&str; 12] = [
    "/usr",
    "/lib",
    "/lib64",
    "/etc/ld.so.cache",
    "/etc/drirc",
    "/etc/glvnd",
    "/etc/egl",
    "/etc/X11",
    "/etc/xkb",
    "/sys/dev/char",
    "/sys/devices",
    "/proc/driver/nvidia",
];

/// The graphics card's devices, and the two every library may count on.
const DEVICES: [&str; 6] = [
    "/dev/dri",
    "/dev/nvidia0",
    "/dev/nvidiactl",
    "/dev/nvidia-modeset",
    "/dev/null",
    "/dev/zero",
];

/// What the kernel holds this window to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Sandbox {
    /// Nothing, by choice: this window only offers to start a node, and shows none.
    #[default]
    Off,
    /// Nothing: the kernel has no Landlock, or it is switched off.
    Missing,
    /// Nothing: the kernel has Landlock and would not apply it.
    Failed,
    /// All that this version of Landlock can.
    On(u8),
}

impl Sandbox {
    /// One line for the Overview: what this window cannot do, and what it still could.
    pub fn describe(self) -> String {
        let abi = match self {
            Self::Off => return "no sandbox, since it starts programs; it shows no node".into(),
            Self::Missing => return "NO sandbox: this kernel has no Landlock".into(),
            Self::Failed => return "NO sandbox: the kernel would not apply it".into(),
            Self::On(abi) => abi,
        };
        let mut held = vec!["read or change your files", "start programs"];
        let mut open = Vec::new();
        for (from, what) in [
            (3, "empty a file of yours"),
            (4, "open a TCP connection"),
            (9, "reach other programs' sockets"),
            (10, "send over UDP"),
        ] {
            if abi >= from && (from != 9 || NO_OTHER_SOCKETS) {
                // It comes with the first of them.
                if from != 3 {
                    held.push(what);
                }
            } else {
                open.push(what);
            }
        }
        let mut line = format!("sandboxed: it cannot {}", listed(&held));
        if !open.is_empty() {
            line += &format!("; it still could {} (Landlock {abi})", listed(&open));
        }
        line
    }
}

/// `a`, `a or b`, `a, b or c`.
fn listed(what: &[&str]) -> String {
    match what {
        [] => String::new(),
        [one] => (*one).to_owned(),
        [most @ .., last] => format!("{} or {last}", most.join(", ")),
    }
}

/// The display the window will open on, as the library that opens it picks it: Wayland when
/// there is one, else X11.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Display {
    /// Its socket; `None` when it was handed over open.
    Wayland(Option<PathBuf>),
    X11 {
        socket: PathBuf,
        /// The file with what the display wants to be shown.
        authority: Option<PathBuf>,
    },
}

impl Display {
    /// What the environment (`var`) names. An error, for the user, when it names none, or one
    /// over the network: this window opens no connection there.
    pub fn from_env(var: impl Fn(&str) -> Option<OsString>) -> Result<Self, String> {
        let var = |name: &str| var(name).filter(|v| !v.is_empty());
        if let Some(name) = var("WAYLAND_DISPLAY") {
            let name = PathBuf::from(name);
            if name.is_absolute() {
                return Ok(Self::Wayland(Some(name)));
            }
            let run = var("XDG_RUNTIME_DIR")
                .map(PathBuf::from)
                .filter(|run| run.is_absolute())
                .ok_or("WAYLAND_DISPLAY is set and XDG_RUNTIME_DIR is not")?;
            return Ok(Self::Wayland(Some(run.join(name))));
        }
        if var("WAYLAND_SOCKET").is_some() {
            return Ok(Self::Wayland(None));
        }
        let name = var("DISPLAY")
            .ok_or("there is no display: neither WAYLAND_DISPLAY nor DISPLAY is set")?;
        let number = name.to_str().and_then(local_x11).ok_or(
            "DISPLAY names no display of this computer, and this window opens no network \
             connection. Run it where the display is, and forward the node's socket (--socket)",
        )?;
        let authority = var("XAUTHORITY")
            .map(PathBuf::from)
            .or_else(|| var("HOME").map(|home| PathBuf::from(home).join(".Xauthority")));
        Ok(Self::X11 {
            socket: PathBuf::from(format!("/tmp/.X11-unix/X{number}")),
            authority,
        })
    }

    fn socket(&self) -> Option<&Path> {
        match self {
            Self::Wayland(socket) => socket.as_deref(),
            Self::X11 { socket, .. } => Some(socket),
        }
    }
}

/// The number of a display on this computer: `:0`, `:0.1`, `unix:0`.
fn local_x11(name: &str) -> Option<u32> {
    let (host, rest) = name.rsplit_once(':')?;
    let number = rest.split('.').next()?;
    if !matches!(host, "" | "unix") || !number.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    number.parse().ok()
}

/// Give up all that a window on `display` over the node's `socket` does not need. It holds for
/// this thread and all it starts from here on, so it comes before any other thread.
pub fn confine(display: &Display, socket: Option<&Path>) -> Sandbox {
    let status = (|| -> Result<_, RulesetError> {
        let mut rules = Ruleset::default()
            .handle_access(handled())?
            .handle_access(AccessNet::from_all(NEWEST))?
            .scope(scopes())?
            .create()?;
        for (paths, access) in grants(display, socket) {
            // A right that is not given up needs no leave.
            let access = access & handled();
            if !access.is_empty() {
                rules = rules.add_rules(path_beneath_rules(paths, access))?;
            }
        }
        rules.restrict_self()
    })();
    match status {
        Err(_) => Sandbox::Failed,
        Ok(status) => match (status.landlock, status.ruleset) {
            (LandlockStatus::Available { effective_abi, .. }, held)
                if held != RulesetStatus::NotEnforced =>
            {
                Sandbox::On(effective_abi as u8)
            }
            (LandlockStatus::Available { .. }, _) => Sandbox::Failed,
            _ => Sandbox::Missing,
        },
    }
}

/// What it can do to files only where [`grants`] says so.
fn handled() -> BitFlags<AccessFs> {
    let all = AccessFs::from_all(NEWEST);
    if NO_OTHER_SOCKETS {
        all
    } else {
        all & !AccessFs::ResolveUnix
    }
}

/// What it cannot reach outside: a program by a signal, a socket by an abstract name.
fn scopes() -> BitFlags<Scope> {
    let all = Scope::from_all(NEWEST);
    if NO_OTHER_SOCKETS {
        all
    } else {
        all & !Scope::AbstractUnixSocket
    }
}

/// What is left to the window: these paths, and what lies under them, for these uses. One that
/// is not there is passed over.
fn grants(display: &Display, socket: Option<&Path>) -> Vec<(Vec<PathBuf>, BitFlags<AccessFs>)> {
    let read = AccessFs::ReadFile | AccessFs::ReadDir;
    let mut readable: Vec<PathBuf> = READ.iter().map(PathBuf::from).collect();
    // Its own entry, not another program's: the link is followed here.
    readable.push("/proc/self".into());
    if let Display::X11 { authority, .. } = display {
        readable.extend(authority.clone());
    }
    let devices = DEVICES.iter().map(PathBuf::from).collect();
    let sockets = [socket, display.socket()];
    let sockets = sockets.into_iter().flatten().map(Path::to_owned).collect();
    vec![
        (readable, read),
        (devices, read | AccessFs::WriteFile | AccessFs::IoctlDev),
        (sockets, AccessFs::ResolveUnix.into()),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn display(vars: &[(&str, &str)]) -> Result<Display, String> {
        Display::from_env(|name| {
            let found = vars.iter().find(|(n, _)| *n == name);
            found.map(|(_, v)| OsString::from(v))
        })
    }

    #[test]
    fn the_display_is_the_one_the_window_opens_on() {
        let wayland = |p: &str| Ok(Display::Wayland(Some(p.into())));
        let run = ("XDG_RUNTIME_DIR", "/run/user/7");
        assert_eq!(
            display(&[run, ("WAYLAND_DISPLAY", "wayland-1"), ("DISPLAY", ":0")]),
            wayland("/run/user/7/wayland-1")
        );
        assert_eq!(display(&[("WAYLAND_DISPLAY", "/a/b")]), wayland("/a/b"));
        assert!(display(&[("WAYLAND_DISPLAY", "wayland-1")]).is_err());
        assert_eq!(
            display(&[("WAYLAND_SOCKET", "5"), ("DISPLAY", ":0")]),
            Ok(Display::Wayland(None))
        );
        let x11 = |n: u32, authority: Option<&str>| {
            Ok(Display::X11 {
                socket: format!("/tmp/.X11-unix/X{n}").into(),
                authority: authority.map(PathBuf::from),
            })
        };
        assert_eq!(
            display(&[("WAYLAND_DISPLAY", ""), ("DISPLAY", ":1.0"), ("HOME", "/h")]),
            x11(1, Some("/h/.Xauthority"))
        );
        assert_eq!(
            display(&[
                ("DISPLAY", "unix:12"),
                ("XAUTHORITY", "/r/a"),
                ("HOME", "/h")
            ]),
            x11(12, Some("/r/a"))
        );
        assert_eq!(display(&[("DISPLAY", ":0")]), x11(0, None));
        for far in [
            "localhost:10.0",
            "server:0",
            "tcp/server:0",
            "0",
            ":",
            ":x",
            ":+1",
            ":-1",
        ] {
            let why = display(&[("DISPLAY", far)]).unwrap_err();
            assert!(why.contains("no network connection"), "{far}: {why}");
        }
        assert!(display(&[]).unwrap_err().contains("no display"));
    }

    #[test]
    fn nothing_of_the_user_s_is_left_to_it_but_the_x_authority_file() {
        let home = Path::new("/home/a");
        let x11 = display(&[("DISPLAY", ":0"), ("HOME", "/home/a")]).unwrap();
        let wayland = Display::Wayland(Some("/run/user/7/wayland-0".into()));
        for (display, of_home) in [(x11, vec![home.join(".Xauthority")]), (wayland, vec![])] {
            let node = Path::new("/home/a/.local/state/nutflix-manager/run/control.sock");
            let grants = grants(&display, Some(node));
            let file_or_dir = AccessFs::from_all(NEWEST) & !AccessFs::ResolveUnix;
            let used: Vec<PathBuf> = grants
                .iter()
                .filter(|(_, access)| access.intersects(file_or_dir))
                .flat_map(|(paths, _)| paths.clone())
                .filter(|p| {
                    p.starts_with("/home") || p.starts_with("/run") || p.starts_with("/tmp")
                })
                .collect();
            assert_eq!(used, of_home);
            // The two sockets, and only to connect to.
            let (sockets, access) = grants.last().unwrap();
            assert_eq!(*access, AccessFs::ResolveUnix);
            assert_eq!(sockets[..], [node, display.socket().unwrap()]);
            // And no program to start.
            assert!(grants.iter().all(|(_, a)| !a.contains(AccessFs::Execute)));
        }
    }

    #[test]
    #[cfg(not(feature = "a11y"))]
    fn it_says_what_the_kernel_leaves_open() {
        assert_eq!(
            Sandbox::On(10).describe(),
            "sandboxed: it cannot read or change your files, start programs, open a TCP \
             connection, reach other programs' sockets or send over UDP"
        );
        assert_eq!(
            Sandbox::On(6).describe(),
            "sandboxed: it cannot read or change your files, start programs or open a TCP \
             connection; it still could reach other programs' sockets or send over UDP \
             (Landlock 6)"
        );
        assert_eq!(
            Sandbox::On(1).describe(),
            "sandboxed: it cannot read or change your files or start programs; it still could \
             empty a file of yours, open a TCP connection, reach other programs' sockets or send \
             over UDP (Landlock 1)"
        );
    }

    /// The session bus is every program's, and a screen reader's support needs it.
    #[test]
    #[cfg(feature = "a11y")]
    fn with_a_screen_reader_s_support_other_programs_can_be_reached() {
        assert_eq!(
            Sandbox::On(10).describe(),
            "sandboxed: it cannot read or change your files, start programs, open a TCP \
             connection or send over UDP; it still could reach other programs' sockets \
             (Landlock 10)"
        );
        assert!(!handled().contains(AccessFs::ResolveUnix));
        assert_eq!(scopes(), Scope::Signal);
    }

    #[test]
    fn it_says_when_there_is_none() {
        for none in [Sandbox::Missing, Sandbox::Failed] {
            assert!(none.describe().starts_with("NO sandbox"));
        }
        assert!(Sandbox::Off.describe().starts_with("no sandbox"));
    }
}
