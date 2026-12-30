//! `nutflix-tray`: the icon that opens the window again (ADR 0113, decision 9).
//!
//! Of the three programs only this one speaks D-Bus. It is about the node a window with no
//! option shows, and it asks that node for its numbers only when the icon appears and when its
//! menu is opened or clicked: the rest of the time it takes none of the few connections the
//! node has and adds nothing to its log.

mod icon;

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use ksni::blocking::{Handle, TrayMethods as _};
use ksni::menu::{StandardItem, SubMenu};
use ksni::{MenuItem, OfflineReason, ToolTip};
use nutflix_manager::app::Target;
use nutflix_manager::node::{self, Launched};
use nutflix_manager::proto::{Call, StatusOk, cap};
use nutflix_manager::socket::{self, Client};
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
/// How long an open menu waits for the node, all told.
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
        let node = node_there().is_some();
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

/// Whether this program's icon still answers on the bus. It has a connection of its own there,
/// which can end alone: one message of another program did that before zbus 5.19.1
/// (RUSTSEC-2026-0724). It would then be shown and do nothing for as long as the node runs, and
/// keep the next one out.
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

/// The node a window with no option would show if it were opened now, and its control socket. An
/// open window may show the other one, where the own node was started later: so the menu says
/// which it is.
fn node_there() -> Option<(&'static str, PathBuf)> {
    let node = Target::up(node::app_path().ok().as_deref(), runtime().as_deref())?;
    let which = match node {
        Target::Service(_) => "The service node",
        _ => "Your own node",
    };
    Some((which, node.socket().filter(|s| socket::listens(s))?))
}

/// Which node it is: its control socket, and the key it gave there. Two nodes may be given the
/// same key, and one socket is one node's after another's. The same one started again is still
/// the same.
type Which = (PathBuf, String);

/// What the node said when the menu was last opened or clicked.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Node {
    Up {
        which: &'static str,
        socket: PathBuf,
        status: StatusOk,
        key: Option<String>,
        /// Whether it may be stopped from here.
        stoppable: bool,
    },
    /// It is there, but no answer came in time.
    Silent(&'static str),
    Gone,
}

impl Node {
    fn ask() -> Self {
        let Some((which, socket)) = node_there() else {
            return Self::Gone;
        };
        let asked = Client::connect_as(&socket, &client(), ANSWER).and_then(|mut c| {
            let status = c.call_as(&Call::Status)?;
            let hello = c.hello();
            Ok((status, hello.node.clone(), hello.has(cap::SHUTDOWN)))
        });
        match asked {
            Ok((status, key, stoppable)) => Self::Up {
                which,
                socket,
                status,
                key,
                stoppable,
            },
            Err(_) => Self::Silent(which),
        }
    }

    /// The node, if it may be stopped from here. By the time that is clicked, another may
    /// answer, so one without a key is not offered.
    fn to_stop(&self) -> Option<Which> {
        match self {
            Self::Up {
                socket,
                key: Some(key),
                stoppable: true,
                ..
            } => Some((socket.clone(), key.clone())),
            _ => None,
        }
    }

    /// One line for the menu. Numbers only: nothing a stranger wrote is ever in it.
    fn line(&self) -> String {
        match self {
            Self::Up {
                which, status: s, ..
            } => {
                let mut line = format!(
                    "{which}: Seeding {} · Downloading {}",
                    s.seeding, s.downloading
                );
                if s.failed > 0 {
                    line += &format!(" · Failed {}", s.failed);
                }
                line
            }
            Self::Silent(which) => format!("{which} does not answer"),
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
    /// The nodes that were told to stop and did not say that they do: each may have refused, or
    /// still be at it.
    unconfirmed: BTreeSet<Which>,
    /// The node the menu offered to stop last, and whether the menu has its odd entry: that one
    /// comes or goes with each other node ([`Icon::menu`]).
    offered: Option<Which>,
    odd: bool,
}

impl Icon {
    fn new(tray: TrayGone) -> Self {
        let mut icon = Self {
            tray,
            node: Node::Gone,
            window_open: window_is_open(None),
            window: None,
            failed: false,
            unconfirmed: BTreeSet::new(),
            offered: None,
            odd: false,
        };
        icon.look();
        icon
    }

    /// Ask the node for its numbers anew. One that is gone needs no other try to stop it, be it
    /// this one or the other.
    fn look(&mut self) {
        self.unconfirmed.retain(|(at, _)| socket::listens(at));
        self.show(Node::ask());
    }

    /// The menu is about `node` from now on. Any other that was at its socket before is gone.
    fn show(&mut self, node: Node) {
        if let Node::Up { socket, key, .. } = &node {
            self.unconfirmed
                .retain(|(at, k)| at != socket || Some(k) == key.as_ref());
        }
        if let Some(which) = node.to_stop() {
            let before = self.offered.replace(which.clone());
            self.odd ^= before.is_some_and(|before| before != which);
        }
        self.node = node;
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

    /// Stop the node that the menu which was clicked in was about, and no other that is at its
    /// socket by now.
    fn stop(&mut self, which: &Which) {
        let (socket, key) = which;
        let stops = Client::connect_as(socket, &client(), ANSWER).is_ok_and(|mut c| {
            c.hello().node.as_ref() == Some(key) && c.call(&Call::Shutdown).is_ok()
        });
        if stops {
            self.unconfirmed.remove(which);
        } else {
            self.unconfirmed.insert(which.clone());
        }
        self.look();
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
        self.look();
        self.window_open = window_is_open(self.window.as_ref());
    }

    /// Always the same entries in the same order: a menu that is open is then only changed in
    /// its words, and a click never lands on another entry than the one it was meant for. Only
    /// where it offers to stop another node than before does one that is never shown come or go:
    /// the entries get new numbers then, and a click that was on its way from the menu before it
    /// is not taken for one in this one.
    fn menu(&self) -> Vec<MenuItem<Self>> {
        let open = match (self.window_open, self.failed) {
            (true, _) => "The window is open",
            (false, false) => "Open",
            (false, true) => "Open (the last try failed)",
        };
        let to_stop = self.node.to_stop();
        let stop = match &to_stop {
            Some(which) if self.unconfirmed.contains(which) => {
                "Stop node (the last try was not confirmed)"
            }
            _ => "Stop node",
        };
        let may_stop = to_stop.is_some();
        let mut stop_now = StandardItem {
            label: "Stop seeding, downloading and publishing now".into(),
            ..StandardItem::default()
        };
        if let Some(which) = to_stop {
            stop_now.activate = Box::new(move |icon: &mut Self| icon.stop(&which));
        }
        let mut submenu = vec![stop_now.into()];
        if self.odd {
            submenu.push(
                StandardItem {
                    visible: false,
                    ..StandardItem::default()
                }
                .into(),
            );
        }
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
            // publish it is at is cut off. The desktop draws them and says which was clicked;
            // a program that could say so in its place can stop the node without the icon.
            SubMenu {
                label: stop.into(),
                visible: may_stop,
                submenu,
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
    use super::*;

    const SOCKET: &str = "/run/control.sock";

    fn which(key: &str, socket: &str) -> Which {
        (socket.into(), key.repeat(32))
    }

    /// A node with this key, at the same socket as any other.
    fn of(key: &str, status: StatusOk, stoppable: bool) -> Node {
        Node::Up {
            which: "Your own node",
            socket: SOCKET.into(),
            status,
            key: Some(key.repeat(32)),
            stoppable,
        }
    }

    fn up(status: StatusOk, may_stop: bool) -> Node {
        of("ab", status, may_stop)
    }

    fn icon(node: Node) -> Icon {
        Icon {
            tray: TrayGone::default(),
            node,
            window_open: false,
            window: None,
            failed: false,
            unconfirmed: BTreeSet::new(),
            offered: None,
            odd: false,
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
        let mut icon = icon(up(status, true));
        let entry = |label: &str, on: bool, there: bool| (label.to_owned(), on, there);
        assert_eq!(
            entries(&icon),
            [
                entry("Open", true, true),
                entry("Your own node: Seeding 12 · Downloading 1", false, true),
                entry("-", false, true),
                entry("Stop node", true, true),
            ]
        );
        // One that did not confirm that it stops, and another that was not told to.
        for (told, label) in [
            ("ab", "Stop node (the last try was not confirmed)"),
            ("cd", "Stop node"),
        ] {
            icon.unconfirmed = BTreeSet::from([which(told, SOCKET)]);
            assert_eq!(entries(&icon)[3], entry(label, true, true));
        }
        icon.unconfirmed.clear();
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
                entry(
                    "Your own node: Seeding 12 · Downloading 1 · Failed 2",
                    false,
                    true
                ),
                entry("-", false, true),
                entry("Stop node", true, false),
            ]
        );
        icon.window_open = false;
        icon.failed = true;
        for (node, line) in [
            (
                Node::Silent("The service node"),
                "The service node does not answer",
            ),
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

    /// It makes no difference whether the other one may be stopped from here, nor to a node with
    /// the same key at another socket.
    #[test]
    fn a_node_whose_socket_another_one_has_is_gone() {
        let status = StatusOk::default;
        let (here, there) = (which("ab", SOCKET), which("ab", "/run/other.sock"));
        for stoppable in [true, false] {
            let mut icon = icon(Node::Gone);
            icon.unconfirmed = BTreeSet::from([here.clone(), there.clone()]);
            for (node, left) in [
                (of("ab", status(), stoppable), 2),
                (Node::Silent("Your own node"), 2),
                (of("cd", status(), stoppable), 1),
            ] {
                icon.show(node);
                assert_eq!(icon.unconfirmed.len(), left);
            }
            assert_eq!(icon.unconfirmed, BTreeSet::from([there.clone()]));
        }
    }

    /// The library gives the entries new numbers when there is one more or one less, not when
    /// they only say or do something else.
    #[test]
    fn the_menu_has_new_numbers_for_each_other_node_it_offers_to_stop() {
        let of = |key| of(key, StatusOk::default(), true);
        let mut icon = icon(Node::Gone);
        for (node, more) in [
            (of("ab"), 0),
            (of("ab"), 0),
            (Node::Gone, 0),
            (of("cd"), 1),
            (Node::Silent("Your own node"), 1),
            (up(StatusOk::default(), false), 1),
            (of("cd"), 1),
            (of("ab"), 0),
        ] {
            icon.show(node);
            let Some(MenuItem::SubMenu(stop)) = ksni::Tray::menu(&icon).pop() else {
                panic!("it is the last entry");
            };
            let shown: Vec<_> = stop
                .submenu
                .iter()
                .map(|item| match item {
                    MenuItem::Standard(i) => i.visible,
                    other => panic!("{other:?}"),
                })
                .collect();
            assert_eq!(shown, [&[true][..], &[false][..more]].concat());
        }
    }
}
