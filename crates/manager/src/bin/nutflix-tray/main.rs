//! `nutflix-tray`: the icon that opens the window again (ADR 0113, decision 9).
//!
//! Of the three programs only this one speaks D-Bus. It is about the node a window with no
//! option shows, and it asks that node for its numbers only when the icon appears and when its
//! menu is opened or clicked: the rest of the time it takes none of the few connections the
//! node has and adds nothing to its log.

mod icon;

use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use ksni::blocking::{Handle, TrayMethods as _};
use ksni::menu::{StandardItem, SubMenu};
use ksni::{MenuItem, OfflineReason, ToolTip};
use nutflix_manager::app::Target;
use nutflix_manager::node::{self, Launched};
use nutflix_manager::proto::{Call, StatusOk, cap};
use nutflix_manager::socket::Client;
use nutflix_manager::{harden, tray};
use zbus::blocking::fdo::DBusProxy;
use zbus::blocking::{Connection, MessageIterator, connection};
use zbus::fdo::RequestNameFlags;

const USAGE: &str = "\
usage: nutflix-tray

The tray icon of the node on this computer: your own, else the service node. Its menu opens
the window (nutflix-manager), shows the node's numbers and can stop your own node. The window
starts it. It ends when the node, or the desktop's tray, has been gone for 30 s, and at once
where the desktop shows no tray icons or another nutflix-tray runs.
";

/// The name one icon at a time has on the session bus.
const NAME: &str = "pro.sovtech.NutflixTray";
/// How often it looks whether the node is there.
const LOOK: Duration = Duration::from_secs(5);
/// How long the node, or the desktop's tray, may be gone: either may only be starting again.
const GONE: Duration = Duration::from_secs(30);
/// How long an open menu waits for the node.
const ANSWER: Duration = Duration::from_millis(500);
/// How long the bus, or this program's own icon over it, may take to answer.
const PING: Duration = Duration::from_secs(10);

fn main() -> ExitCode {
    harden::early();
    let mut args = std::env::args_os().skip(1);
    if let Some(arg) = args.next() {
        if (arg == "--help" || arg == "-h") && args.next().is_none() {
            print!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        eprintln!("nutflix-tray: it takes no arguments\n\n{USAGE}");
        return ExitCode::from(2);
    }
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            eprintln!("nutflix-tray: {why}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let bus = connection::Builder::session()
        .and_then(|b| b.method_timeout(PING).build())
        .map_err(|e| format!("no session bus: {e}"))?;
    match bus.request_name_with_flags(NAME, RequestNameFlags::DoNotQueue.into()) {
        Ok(_) => {}
        Err(zbus::Error::NameTaken) => return Ok(()),
        Err(e) => return Err(format!("the session bus: {e}")),
    }
    // The bus goes with the session: without it there is no icon left to show.
    let session = MessageIterator::from(&bus);
    std::thread::spawn(move || {
        session.take_while(Result::is_ok).for_each(drop);
        std::process::exit(0);
    });

    let tray = TrayGone::default();
    // Whether this desktop was seen to have a tray: on one that has none this ends at once.
    let mut tray_seen = false;
    let mut icon: Option<Handle<Icon>> = None;
    let mut node_seen = Instant::now();
    loop {
        let node = socket().is_some_and(|s| node_there(&s));
        if node {
            node_seen = Instant::now();
        }
        if node && icon.is_none() && tray.since().is_none() {
            let new = Icon::new(tray.clone()).assume_sni_available(tray_seen);
            match new.spawn() {
                Ok(shown) => icon = Some(shown),
                // It was there, and went as the icon came to it.
                Err(ksni::Error::Watcher(zbus::fdo::Error::NoReply(_))) if !tray_seen => {
                    tray_seen = true;
                }
                // The bus went just then, and the session with it.
                Err(ksni::Error::Dbus(zbus::Error::InputOutput(_))) => return Ok(()),
                Err(e) => return Err(format!("this desktop shows no tray icon: {e}")),
            }
        }
        if node_seen.elapsed() >= GONE
            || tray.since().is_some_and(|went| went.elapsed() >= GONE)
            || icon.as_ref().is_some_and(Handle::is_closed)
            || (icon.is_some() && !icon_answers(&bus))
        {
            break;
        }
        std::thread::sleep(LOOK);
    }
    // It ends with the program: let go of before that, one that was cut off panics on its thread.
    std::mem::forget(icon);
    Ok(())
}

/// Whether this program's icon still answers on the bus. One message of another program can end the
/// icon's connection there (RUSTSEC-2026-0724, `deny.toml`). It would then be shown and do nothing
/// for as long as the node runs, and keep the next one out.
fn icon_answers(bus: &Connection) -> bool {
    let ours = format!("org.kde.StatusNotifierItem-{}-", std::process::id());
    let names = DBusProxy::new(bus).and_then(|b| Ok(b.list_names()?));
    names.is_ok_and(|names| {
        names.iter().filter(|n| n.starts_with(&ours)).any(|icon| {
            let peer = Some("org.freedesktop.DBus.Peer");
            bus.call_method(
                Some(icon.as_str()),
                "/StatusNotifierItem",
                peer,
                "Ping",
                &(),
            )
            .is_ok()
        })
    })
}

/// When the desktop's tray went, while it is gone. The icon hears of it at once, so a tray that
/// comes and goes between two looks is counted from when it last went.
#[derive(Debug, Clone, Default)]
struct TrayGone(Arc<Mutex<Option<Instant>>>);

impl TrayGone {
    fn since(&self) -> Option<Instant> {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn set(&self, went: Option<Instant>) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = went;
    }
}

fn runtime() -> Option<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from)
}

/// The control socket of the node a window with no option would show, if one is there.
fn socket() -> Option<PathBuf> {
    Target::up(node::app_path().ok().as_deref(), runtime().as_deref())?.socket()
}

/// Whether a node listens on `socket`, and did not leave the file behind as it died. A datagram
/// socket cannot be connected to it, so the kernel answers this and the node notices nothing.
fn node_there(socket: &Path) -> bool {
    UnixDatagram::unbound()
        .and_then(|probe| probe.connect(socket))
        .is_err_and(|e| e.raw_os_error() == Some(rustix::io::Errno::PROTOTYPE.raw_os_error()))
}

/// What the node said when the menu was last opened or clicked.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Node {
    Up {
        socket: PathBuf,
        status: StatusOk,
        /// The node's key, if it may be stopped from here: by the time that is clicked,
        /// another may answer.
        stoppable: Option<String>,
    },
    /// It is there, but no answer came in time.
    Silent,
    Gone,
}

impl Node {
    fn ask() -> Self {
        let Some(socket) = socket().filter(|s| node_there(s)) else {
            return Self::Gone;
        };
        let asked = Client::connect_as(&socket, &client(), ANSWER).and_then(|mut c| {
            let status = c.call_as(&Call::Status)?;
            let hello = c.hello();
            let stoppable = hello.node.clone().filter(|_| hello.has(cap::SHUTDOWN));
            Ok((status, stoppable))
        });
        match asked {
            Ok((status, stoppable)) => Self::Up {
                socket,
                status,
                stoppable,
            },
            Err(_) => Self::Silent,
        }
    }

    /// One line for the menu. Numbers only: nothing a stranger wrote is ever in it.
    fn line(&self) -> String {
        match self {
            Self::Up { status: s, .. } => {
                let mut line = format!("Seeding {} · Downloading {}", s.seeding, s.downloading);
                if s.failed > 0 {
                    line += &format!(" · Failed {}", s.failed);
                }
                line
            }
            Self::Silent => "The node does not answer".into(),
            Self::Gone => "The node is not running".into(),
        }
    }
}

/// What this program calls itself in `hello`.
fn client() -> String {
    format!("nutflix-tray/{}", env!("CARGO_PKG_VERSION"))
}

struct Icon {
    /// For [`run`].
    tray: TrayGone,
    node: Node,
    window_open: bool,
    /// The window it opened last: that one is open before it holds its lock.
    window: Option<Launched>,
    /// Whether the last window it tried to open did not start.
    failed: bool,
}

impl Icon {
    fn new(tray: TrayGone) -> Self {
        Self {
            tray,
            node: Node::ask(),
            window_open: window_is_open(None),
            window: None,
            failed: false,
        }
    }

    fn open(&mut self) {
        self.window_open = window_is_open(self.window.as_ref());
        if self.window_open {
            return;
        }
        let window = tray::open_window(ksni::current_xdg_activation_token());
        self.failed = window.is_err();
        self.window_open = window.is_ok();
        self.window = window.ok();
    }

    /// Stop the node the menu was about, if that one may be stopped.
    fn stop(&mut self) {
        if let Node::Up {
            socket,
            stoppable: Some(key),
            ..
        } = &self.node
            && let Ok(mut c) = Client::connect_as(socket, &client(), ANSWER)
            && c.hello().node.as_ref() == Some(key)
        {
            let _ = c.call(&Call::Shutdown);
        }
        self.node = Node::ask();
    }
}

/// Whether a window is open: `ours`, or any that holds the lock.
fn window_is_open(ours: Option<&Launched>) -> bool {
    ours.is_some_and(|w| w.ended().is_none())
        || runtime().is_some_and(|run| tray::window_is_open(&run))
}

impl ksni::Tray for Icon {
    fn id(&self) -> String {
        "nutflix-tray".into()
    }

    fn title(&self) -> String {
        "Nutflix".into()
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        icon::all()
    }

    fn tool_tip(&self) -> ToolTip {
        ToolTip {
            title: "Nutflix".into(),
            ..ToolTip::default()
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        self.open();
    }

    fn menu_about_to_show(&mut self) {
        self.node = Node::ask();
        self.window_open = window_is_open(self.window.as_ref());
    }

    /// Always the same entries in the same order: a menu that is open is then only changed in
    /// its words, and a click never lands on another entry than the one it was meant for.
    fn menu(&self) -> Vec<MenuItem<Self>> {
        let open = match (self.window_open, self.failed) {
            (true, _) => "The window is open",
            (false, false) => "Open",
            (false, true) => "Open (the last try failed)",
        };
        let may_stop = matches!(&self.node, Node::Up { stoppable, .. } if stoppable.is_some());
        vec![
            StandardItem {
                label: open.into(),
                enabled: !self.window_open,
                activate: Box::new(Self::open),
                ..StandardItem::default()
            }
            .into(),
            StandardItem {
                label: self.node.line(),
                enabled: false,
                ..StandardItem::default()
            }
            .into(),
            MenuItem::Separator,
            // Two clicks: it seeds and downloads nothing until it is started again, and a
            // publish it is at is cut off.
            SubMenu {
                label: "Stop node".into(),
                visible: may_stop,
                submenu: vec![
                    StandardItem {
                        label: "Stop seeding, downloading and publishing now".into(),
                        activate: Box::new(Self::stop),
                        ..StandardItem::default()
                    }
                    .into(),
                ],
                ..SubMenu::default()
            }
            .into(),
        ]
    }

    fn watcher_online(&self) {
        self.tray.set(None);
    }

    /// The desktop's tray went, maybe just as the icon came to it. It comes back when the shell
    /// only started again, not when the session ended ([`run`] waits as long as for a node). Any
    /// other error is the end.
    fn watcher_offline(&self, reason: OfflineReason) -> bool {
        use zbus::fdo::Error::{NoReply, ServiceUnknown};
        self.tray.set(Some(Instant::now()));
        matches!(
            reason,
            OfflineReason::No
                | OfflineReason::Error(ksni::Error::Watcher(NoReply(_) | ServiceUnknown(_)))
        )
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixListener;

    use super::*;

    fn up(status: StatusOk, may_stop: bool) -> Node {
        Node::Up {
            socket: PathBuf::from("/run/control.sock"),
            status,
            stoppable: may_stop.then(|| "ab".repeat(32)),
        }
    }

    /// Each entry's words, whether it can be clicked and whether it is there.
    fn entries(icon: &Icon) -> Vec<(String, bool, bool)> {
        ksni::Tray::menu(icon)
            .into_iter()
            .map(|item| match item {
                MenuItem::Standard(i) => (i.label, i.enabled, i.visible),
                MenuItem::SubMenu(i) => (i.label, i.enabled, i.visible),
                MenuItem::Separator => ("-".into(), false, true),
                other => panic!("{other:?}"),
            })
            .collect()
    }

    #[test]
    fn the_menu_shows_numbers_and_never_changes_its_entries() {
        let status = StatusOk {
            seeding: 12,
            downloading: 1,
            ..StatusOk::default()
        };
        let mut icon = Icon {
            tray: TrayGone::default(),
            node: up(status, true),
            window_open: false,
            window: None,
            failed: false,
        };
        let entry = |label: &str, on: bool, there: bool| (label.to_owned(), on, there);
        assert_eq!(
            entries(&icon),
            [
                entry("Open", true, true),
                entry("Seeding 12 · Downloading 1", false, true),
                entry("-", false, true),
                entry("Stop node", true, true),
            ]
        );
        // A node its operator runs is not this icon's to stop, and a window that is open is
        // not opened twice.
        let failed = StatusOk {
            failed: 2,
            ..status
        };
        icon.node = up(failed, false);
        icon.window_open = true;
        assert_eq!(
            entries(&icon),
            [
                entry("The window is open", false, true),
                entry("Seeding 12 · Downloading 1 · Failed 2", false, true),
                entry("-", false, true),
                entry("Stop node", true, false),
            ]
        );
        icon.window_open = false;
        icon.failed = true;
        for (node, line) in [
            (Node::Silent, "The node does not answer"),
            (Node::Gone, "The node is not running"),
        ] {
            icon.node = node;
            assert_eq!(
                entries(&icon),
                [
                    entry("Open (the last try failed)", true, true),
                    entry(line, false, true),
                    entry("-", false, true),
                    entry("Stop node", true, false),
                ]
            );
        }
    }

    /// It tells a node that listens from the socket file of one that died, and the node hears
    /// nothing of it.
    #[test]
    fn a_node_is_there_while_it_listens_and_is_not_told() {
        let dir = std::env::temp_dir().join(format!("nutflix-tray-there-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("control.sock");
        assert!(!node_there(&path), "no file");
        let node = UnixListener::bind(&path).unwrap();
        node.set_nonblocking(true).unwrap();
        assert!(node_there(&path));
        let heard = node.accept().unwrap_err().kind();
        assert_eq!(heard, std::io::ErrorKind::WouldBlock);
        drop(node);
        assert!(path.exists() && !node_there(&path), "left behind");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
