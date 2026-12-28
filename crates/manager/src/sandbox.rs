//! The window's own sandbox (ADR 0113, decision 10): Landlock for files and other programs'
//! sockets, and a filter on the calls it makes (seccomp) for the network.
//!
//! A window that shows a node reads what strangers wrote. Before it connects to the node or to
//! the display it gives up, for good, all it does not need: from then on it reads the system's
//! files and none of its user's, writes nothing, starts no program, makes no network socket,
//! and reaches the node's socket and the display's alone. How much of that holds depends on
//! the kernel, and the Overview says it ([`Sandbox::describe`]).

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

use landlock::{
    ABI, Access as _, AccessFs, AccessNet, BitFlags, LandlockStatus, Ruleset, RulesetAttr as _,
    RulesetCreatedAttr as _, RulesetError, RulesetStatus, Scope, path_beneath_rules,
};
use seccompiler::{
    BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
    SeccompRule, TargetArch,
};

use crate::socket;

/// The newest version of Landlock whose rights are asked for. An older kernel gives what it has.
const NEWEST: ABI = ABI::V10;

/// Whether other programs' sockets are closed to it, on Wayland. Not with a screen reader's
/// support built in: that needs the session bus, over which every program of the user's can be
/// reached. For X11 see [`scopes`].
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
    /// All that this kernel would.
    On {
        /// The version of Landlock that applies; 0 for none.
        landlock: u8,
        /// Whether the calls it has no use for are refused: network sockets and new programs.
        calls: bool,
        /// Whether it is on an X11 display, where each program can type into the others' windows.
        x11: bool,
    },
}

impl Sandbox {
    /// One line for the Overview: what this window cannot do, and what it still could.
    pub fn describe(self) -> String {
        let Self::On {
            landlock,
            calls,
            x11,
        } = self
        else {
            return "no sandbox, since it starts programs; it shows no node".into();
        };
        let (mut held, mut open) = (Vec::new(), Vec::new());
        for (given_up, what) in [
            (landlock >= 1, "read or change your files"),
            (landlock >= 1 || calls, "start programs"),
            // Landlock's rules are for TCP, and from version 10 for UDP: not all there is.
            (calls, "use the network"),
            (
                landlock >= 9 && NO_OTHER_SOCKETS && !x11,
                "reach other programs' sockets",
            ),
        ] {
            if given_up { &mut held } else { &mut open }.push(what);
        }
        if (1..3).contains(&landlock) {
            open.insert(0, "empty a file of yours");
        }
        if x11 {
            open.push("type into your other windows");
        }
        if held.is_empty() {
            return format!("NO sandbox: it could {}", listed(&open));
        }
        let mut line = format!("sandboxed: it cannot {}", listed(&held));
        if !open.is_empty() {
            let version = match landlock {
                0 => "no Landlock".into(),
                n => format!("Landlock {n}"),
            };
            let display = if x11 { "X11, " } else { "" };
            line += &format!("; it still could {} ({display}{version})", listed(&open));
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
        // The library takes one handed over open before any that is named.
        if var("WAYLAND_SOCKET").is_some() {
            return Ok(Self::Wayland(None));
        }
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

    /// Whether another window can open once this one is gone: not on a display that was only
    /// handed over open, since that is good for one.
    pub fn opens_again(var: impl Fn(&str) -> Option<OsString>) -> bool {
        let named = |name: &str| (name != "WAYLAND_SOCKET").then(|| var(name)).flatten();
        Self::from_env(named).is_ok()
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
///
/// What the kernel does not have is left out, and said ([`Sandbox::describe`]). An error, for
/// the user, is what it has and did not give: no window opens on that.
pub fn confine(display: &Display, socket: Option<&Path>) -> Result<Sandbox, String> {
    Ok(Sandbox::On {
        landlock: paths(display, socket).map_err(|e| format!("Landlock: {e}"))?,
        calls: calls().map_err(|e| format!("the filter on its calls: {e}"))?,
        x11: matches!(display, Display::X11 { .. }),
    })
}

/// Landlock's part. The version that applies, or 0 where the kernel has none or none is on.
fn paths(display: &Display, socket: Option<&Path>) -> Result<u8, RulesetError> {
    let mut rules = Ruleset::default()
        .handle_access(handled())?
        .handle_access(AccessNet::from_all(NEWEST))?
        .scope(scopes(display))?
        .create()?;
    for (paths, access) in grants(display, socket) {
        // A right that is not given up needs no leave.
        let access = access & handled();
        if !access.is_empty() {
            rules = rules.add_rules(path_beneath_rules(paths, access))?;
        }
    }
    let status = rules.restrict_self()?;
    Ok(match status.landlock {
        LandlockStatus::Available { effective_abi, .. }
            if status.ruleset != RulesetStatus::NotEnforced =>
        {
            effective_abi as u8
        }
        _ => 0,
    })
}

/// The filter's part: the calls of [`refused`] fail as forbidden, and every other goes through.
/// A call made the way of another processor (32-bit code on a 64-bit one) ends the window.
/// False where there are no such filters, for this processor or in this kernel.
fn calls() -> Result<bool, seccompiler::Error> {
    let Ok(arch) = TargetArch::try_from(std::env::consts::ARCH) else {
        return Ok(false);
    };
    let forbidden = SeccompAction::Errno(libc::EACCES as u32);
    let filter = SeccompFilter::new(refused()?, SeccompAction::Allow, forbidden, arch)?;
    let program: BpfProgram = filter.try_into()?;
    match seccompiler::apply_filter(&program) {
        Err(seccompiler::Error::Seccomp(e)) if no_filters(&e) => Ok(false),
        applied => applied.map(|()| true),
    }
}

/// Whether `e` says that the kernel has no filters on calls, not that it did not take this one.
fn no_filters(e: &io::Error) -> bool {
    match e.raw_os_error() {
        Some(libc::ENOSYS) => true,
        // It says the same of a filter that is wrong; this file is there where it has them.
        Some(libc::EINVAL) => !Path::new("/proc/sys/kernel/seccomp/actions_avail").exists(),
        _ => false,
    }
}

/// The calls refused, each with when: none given is always.
///
/// A socket of any kind but the Unix one, which is what the node, the display and the clipboard
/// are reached by. That takes in what Landlock's rules for TCP and UDP leave out, such as
/// multipath TCP. `io_uring` goes too, since it makes sockets without the call that is refused.
fn refused() -> Result<BTreeMap<i64, Vec<SeccompRule>>, seccompiler::BackendError> {
    let not_unix = || {
        let unix = libc::AF_UNIX as u64;
        SeccompCondition::new(0, SeccompCmpArgLen::Dword, SeccompCmpOp::Ne, unix)
            .and_then(|other| SeccompRule::new(vec![other]))
    };
    let mut rules = BTreeMap::from([
        (libc::SYS_socket, vec![not_unix()?]),
        (libc::SYS_io_uring_setup, vec![]),
        (libc::SYS_execve, vec![]),
        (libc::SYS_execveat, vec![]),
    ]);
    if cfg!(target_arch = "x86_64") {
        // The same calls by their x32 numbers, which a kernel may take from any program.
        const X32: i64 = 0x4000_0000;
        rules.insert(X32 | libc::SYS_socket, vec![not_unix()?]);
        for call in [libc::SYS_io_uring_setup, 520, 545] {
            rules.insert(X32 | call, vec![]);
        }
    }
    Ok(rules)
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
///
/// On X11 the names stay open. The library that connects to the display tries one before it
/// tries the display's file, and it goes on to the file only when nothing listens by that name:
/// refused, it gives up, and no window opens. Little is lost with them where a window can type
/// into a terminal's.
fn scopes(display: &Display) -> BitFlags<Scope> {
    let all = Scope::from_all(NEWEST);
    if NO_OTHER_SOCKETS && !matches!(display, Display::X11 { .. }) {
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
    let display = display.socket().map(Path::to_owned);
    let sockets = socket.map(reach).into_iter().chain(display).collect();
    vec![
        (readable, read),
        (devices, read | AccessFs::WriteFile | AccessFs::IoctlDev),
        (sockets, AccessFs::ResolveUnix.into()),
    ]
}

/// By what the node's `socket` is reached: its directory, so that one made anew there is reached
/// too, when that is closed to other users and has nothing in it but the socket and the node's
/// lock. Else other sockets may be there, and only the one there is now is reached.
fn reach(socket: &Path) -> PathBuf {
    let its_own = |dir: &Path| -> io::Result<bool> {
        for entry in std::fs::read_dir(dir)? {
            let name = entry?.file_name();
            if Some(&*name) != socket.file_name() && name != "control.lock" {
                return Ok(false);
            }
        }
        Ok(true)
    };
    match socket::check_dir(socket) {
        Ok(dir) if its_own(dir).unwrap_or(false) => dir.to_owned(),
        _ => socket.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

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
        // One handed over open goes first, so what the others say does not matter.
        for other in [("DISPLAY", ":0"), ("WAYLAND_DISPLAY", "wayland-1")] {
            assert_eq!(
                display(&[("WAYLAND_SOCKET", "5"), other]),
                Ok(Display::Wayland(None))
            );
        }
        assert_eq!(
            display(&[("WAYLAND_SOCKET", ""), ("WAYLAND_DISPLAY", "/a/b")]),
            wayland("/a/b")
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
    fn a_display_only_handed_over_is_good_for_one_window() {
        let again = |vars: &[(&str, &str)]| {
            Display::opens_again(|name| {
                let found = vars.iter().find(|(n, _)| *n == name);
                found.map(|(_, v)| OsString::from(v))
            })
        };
        let handed = ("WAYLAND_SOCKET", "5");
        assert!(!again(&[handed]));
        assert!(!again(&[handed, ("WAYLAND_DISPLAY", "wayland-1")]));
        assert!(again(&[handed, ("WAYLAND_DISPLAY", "/a/b")]));
        assert!(again(&[handed, ("DISPLAY", ":0")]));
        assert!(again(&[("DISPLAY", ":0")]));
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
    fn a_node_is_reached_by_its_directory_only_when_that_is_its_own() {
        let dir = std::env::temp_dir().join(format!("nutflix-reach-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mode = |mode| {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        let socket = dir.join("a.sock");
        assert_eq!(reach(&socket), socket, "no directory");
        std::fs::create_dir(&dir).unwrap();
        mode(0o700);
        assert_eq!(reach(&socket), dir, "not there yet");
        for its_own in ["a.sock", "control.lock"] {
            std::fs::write(dir.join(its_own), "").unwrap();
            assert_eq!(reach(&socket), dir, "{its_own}");
        }
        mode(0o750);
        assert_eq!(reach(&socket), socket, "open to a group");
        mode(0o700);
        std::fs::write(dir.join("b.sock"), "").unwrap();
        assert_eq!(reach(&socket), socket, "another's");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The kernel takes so many filters and rulesets from one program, and then no more.
    #[test]
    fn what_the_kernel_has_and_does_not_give_is_an_error() {
        let refused = std::thread::spawn(|| (0..5000).find_map(|_| calls().err()));
        let why = refused.join().unwrap().expect("no filter was refused");
        assert!(matches!(why, seccompiler::Error::Seccomp(_)), "{why}");

        let display = Display::Wayland(None);
        let refused = std::thread::spawn(move || {
            if paths(&display, None).unwrap() == 0 {
                return None;
            }
            let refused = (0..50).find_map(|_| confine(&display, None).err());
            Some(refused.expect("no ruleset was refused"))
        });
        let Some(why) = refused.join().unwrap() else {
            eprintln!("NOT TRIED: this kernel has no Landlock");
            return;
        };
        assert!(why.starts_with("Landlock: "), "{why}");
    }

    #[test]
    fn a_kernel_with_no_filters_is_not_one_that_refuses_them() {
        let e = io::Error::from_raw_os_error;
        assert!(no_filters(&e(libc::ENOSYS)));
        for refused in [libc::EINVAL, libc::ENOMEM, libc::EPERM, libc::EACCES] {
            assert!(!no_filters(&e(refused)), "{refused}");
        }
    }

    #[test]
    #[cfg(not(feature = "a11y"))]
    fn it_says_what_the_kernel_leaves_open() {
        let on = |landlock, calls, x11| Sandbox::On {
            landlock,
            calls,
            x11,
        };
        let says = |landlock, calls| on(landlock, calls, false).describe();
        assert_eq!(
            says(10, true),
            "sandboxed: it cannot read or change your files, start programs, use the network or \
             reach other programs' sockets"
        );
        assert_eq!(
            says(6, true),
            "sandboxed: it cannot read or change your files, start programs or use the network; \
             it still could reach other programs' sockets (Landlock 6)"
        );
        assert_eq!(
            says(1, false),
            "sandboxed: it cannot read or change your files or start programs; it still could \
             empty a file of yours, use the network or reach other programs' sockets (Landlock 1)"
        );
        assert_eq!(
            says(0, true),
            "sandboxed: it cannot start programs or use the network; it still could read or \
             change your files or reach other programs' sockets (no Landlock)"
        );
        assert_eq!(
            on(10, true, true).describe(),
            "sandboxed: it cannot read or change your files, start programs or use the network; \
             it still could reach other programs' sockets or type into your other windows (X11, \
             Landlock 10)"
        );
    }

    /// The X library gives up when it is refused the display by its abstract name.
    #[test]
    fn only_on_x11_can_it_try_an_abstract_name() {
        let x11 = display(&[("DISPLAY", ":0")]).unwrap();
        assert_eq!(scopes(&x11), Scope::Signal);
        let names = scopes(&Display::Wayland(None)).contains(Scope::AbstractUnixSocket);
        assert_eq!(names, NO_OTHER_SOCKETS);
    }

    /// The session bus is every program's, and a screen reader's support needs it.
    #[test]
    #[cfg(feature = "a11y")]
    fn with_a_screen_reader_s_support_other_programs_can_be_reached() {
        let on = Sandbox::On {
            landlock: 10,
            calls: true,
            x11: false,
        };
        assert_eq!(
            on.describe(),
            "sandboxed: it cannot read or change your files, start programs or use the network; \
             it still could reach other programs' sockets (Landlock 10)"
        );
        assert!(!handled().contains(AccessFs::ResolveUnix));
    }

    #[test]
    fn it_says_when_there_is_none() {
        let none = Sandbox::On {
            landlock: 0,
            calls: false,
            x11: false,
        };
        assert_eq!(
            none.describe(),
            "NO sandbox: it could read or change your files, start programs, use the network or \
             reach other programs' sockets"
        );
        assert!(Sandbox::Off.describe().starts_with("no sandbox"));
    }
}
