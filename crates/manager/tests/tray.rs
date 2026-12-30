//! The real `nutflix-tray` on a session bus of its own, with stand-ins for the desktop's tray and
//! for the window, and a node in memory behind a real socket. It needs `dbus-daemon`, so it runs
//! only when asked to; `check.sh` asks where there is one:
//!
//! ```text
//! cargo test --locked --features tray --test tray -- --ignored
//! ```

use std::collections::HashMap;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::Shutdown;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::time::{Duration, Instant};

use nutflix_manager::fake::Fake;
use nutflix_manager::proto::{self, Call, Reply, Request, StatusOk};
use nutflix_manager::socket::{self, Client};
use nutflix_manager::{node, tray};
use zbus::blocking::{Connection, Proxy, connection};
use zbus::zvariant::{OwnedValue, Value};

/// The stand-in for the window: it writes down how many arguments it was given and the leave to
/// come to the front, and is open until it is told to close.
const WINDOW: &str = r#"#!/bin/sh
printf '%s %s\n' "$#" "$XDG_ACTIVATION_TOKEN" >> "$XDG_RUNTIME_DIR/opened"
while [ ! -e "$XDG_RUNTIME_DIR/close" ]; do sleep 0.05; done
"#;

/// Each test starts programs, and a program being started has a copy of every open file: one at
/// a time, or a file one test just wrote could not be run ("text file busy").
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

/// A program that ends with the test, whatever becomes of that.
struct Running(Child);

impl Running {
    /// How it ended, if it did within `wait`.
    fn ended_within(&mut self, wait: Duration) -> Option<ExitStatus> {
        let mut how = None;
        until(wait, || {
            how = self.0.try_wait().unwrap();
            how.is_some()
        });
        how
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Whether `done` came true within `wait`.
fn until(wait: Duration, mut done: impl FnMut() -> bool) -> bool {
    let by = Instant::now() + wait;
    while !done() {
        if Instant::now() >= by {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    true
}

/// A user's session: its bus and directories, and the programs installed for it.
struct Session {
    dir: PathBuf,
    bus: Running,
    address: String,
    /// While set, a node that is told to shut down hangs up and goes on.
    deaf: Arc<AtomicBool>,
    _alone: MutexGuard<'static, ()>,
}

impl Session {
    fn new(name: &str) -> Self {
        let alone = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("nutflix-tray-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut private = std::fs::DirBuilder::new();
        private.recursive(true).mode(0o700);
        for sub in ["bin", "run/nutflixd", "state/nutflix-manager/run"] {
            private.create(dir.join(sub)).unwrap();
        }
        std::fs::copy(
            env!("CARGO_BIN_EXE_nutflix-tray"),
            dir.join("bin/nutflix-tray"),
        )
        .unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o700)
            .open(dir.join("bin/nutflix-manager"))
            .unwrap()
            .write_all(WINDOW.as_bytes())
            .unwrap();
        let mut bus = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--nopidfile", "--print-address=1"])
            .arg(format!("--address=unix:path={}", dir.join("bus").display()))
            .stdout(Stdio::piped())
            .spawn()
            .expect("this test needs dbus-daemon");
        let mut address = String::new();
        BufReader::new(bus.stdout.take().unwrap())
            .read_line(&mut address)
            .unwrap();
        Self {
            dir,
            bus: Running(bus),
            address: address.trim().to_owned(),
            deaf: Arc::default(),
            _alone: alone,
        }
    }

    fn run_dir(&self) -> PathBuf {
        self.dir.join("run")
    }

    fn icon(&self) -> Running {
        self.icon_on(&self.address, Stdio::inherit())
    }

    /// The icon's program with the bus at `address`, and its complaints sent to `complaints`.
    fn icon_on(&self, address: &str, complaints: Stdio) -> Running {
        let mut icon = Command::new(self.dir.join("bin/nutflix-tray"));
        icon.env("DBUS_SESSION_BUS_ADDRESS", address)
            .env("XDG_RUNTIME_DIR", self.run_dir())
            .env("XDG_STATE_HOME", self.dir.join("state"))
            .stderr(complaints);
        Running(icon.spawn().unwrap())
    }

    /// Another way to the bus, at `name`: its address, and the connections made there, in the
    /// order they came. One that is shut down is cut off from the bus.
    fn wire(&self, name: &str) -> (String, Arc<Mutex<Vec<UnixStream>>>) {
        let (at, bus) = (self.dir.join(name), self.dir.join("bus"));
        let listener = UnixListener::bind(&at).unwrap();
        let made = Arc::<Mutex<Vec<UnixStream>>>::default();
        let connections = made.clone();
        std::thread::spawn(move || {
            for near in listener.incoming() {
                let near = near.unwrap();
                let far = UnixStream::connect(&bus).unwrap();
                for (from, to) in [(&near, &far), (&far, &near)] {
                    let (mut from, mut to) = (from.try_clone().unwrap(), to.try_clone().unwrap());
                    std::thread::spawn(move || {
                        let _ = std::io::copy(&mut from, &mut to);
                        let _ = to.shutdown(Shutdown::Both);
                    });
                }
                connections.lock().unwrap().push(near);
            }
        });
        (format!("unix:path={}", at.display()), made)
    }

    /// The own node's socket.
    fn own(&self) -> PathBuf {
        node::socket(&self.dir.join("state/nutflix-manager"))
    }

    /// The own node, answering as `fake` does.
    fn node(&self, fake: &Arc<Mutex<Fake>>) {
        self.node_at(&self.own(), fake);
    }

    /// A node at `socket`. It ends when it is told to shut down, and leaves its socket's file
    /// behind, as one that was killed does.
    fn node_at(&self, socket: &Path, fake: &Arc<Mutex<Fake>>) {
        let listener = UnixListener::bind(socket).unwrap();
        let (fake, deaf) = (fake.clone(), self.deaf.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                loop {
                    let mut header = [0u8; 4];
                    if stream.read_exact(&mut header).is_err() {
                        break;
                    }
                    let mut body = vec![0u8; proto::frame_len(header).unwrap()];
                    stream.read_exact(&mut body).unwrap();
                    let request: Request = proto::decode(&body).unwrap();
                    let id = request.id;
                    let call = Call::parse(request).unwrap();
                    if matches!(call, Call::Shutdown) && deaf.load(Ordering::SeqCst) {
                        break;
                    }
                    let reply = match fake.lock().unwrap().answer(&call) {
                        Ok(value) => Reply::ok(id, &value),
                        Err(e) => Reply::err_with(id, e),
                    };
                    stream.write_all(&proto::encode(&reply).unwrap()).unwrap();
                    if matches!(call, Call::Shutdown) {
                        return;
                    }
                }
            }
        });
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The stand-in for the desktop's tray: it hands on the name of each icon that comes, and says
/// that it has it after `answers_in`.
struct Watcher {
    icons: mpsc::Sender<String>,
    answers_in: Duration,
}

#[zbus::interface(name = "org.kde.StatusNotifierWatcher")]
impl Watcher {
    fn register_status_notifier_item(&self, service: String) {
        let _ = self.icons.send(service);
        std::thread::sleep(self.answers_in);
    }

    #[zbus(property)]
    fn is_status_notifier_host_registered(&self) -> bool {
        true
    }
}

struct Desktop {
    bus: Connection,
    icons: mpsc::Receiver<String>,
}

impl Desktop {
    fn on(session: &Session) -> Self {
        Self::answering_in(Duration::ZERO, session)
    }

    fn answering_in(answers_in: Duration, session: &Session) -> Self {
        let (tx, icons) = mpsc::channel();
        let watcher = Watcher {
            icons: tx,
            answers_in,
        };
        let bus = connection::Builder::address(session.address.as_str())
            .unwrap()
            .method_timeout(Duration::from_secs(10))
            .serve_at("/StatusNotifierWatcher", watcher)
            .unwrap()
            .name("org.kde.StatusNotifierWatcher")
            .unwrap()
            .build()
            .unwrap();
        Self { bus, icons }
    }

    /// The icon that came, or `None` when none did in time.
    fn icon(&self, wait: Duration) -> Option<Shown> {
        let name = self.icons.recv_timeout(wait).ok()?;
        Some(Shown {
            item: self.proxy(&name, "/StatusNotifierItem", "org.kde.StatusNotifierItem"),
            menu: self.proxy(&name, "/MenuBar", "com.canonical.dbusmenu"),
        })
    }

    fn proxy(&self, name: &str, path: &'static str, interface: &'static str) -> Proxy<'static> {
        Proxy::new(&self.bus, name.to_owned(), path, interface).unwrap()
    }
}

/// The number of an entry of a menu's layout, then those of the entries in it.
fn numbers(entry: &Value<'_>, to: &mut Vec<i32>) {
    match entry {
        Value::Value(entry) => numbers(entry, to),
        Value::Structure(entry) => match entry.fields() {
            [Value::I32(id), _, Value::Array(inner)] => {
                to.push(*id);
                inner.iter().for_each(|entry| numbers(entry, to));
            }
            other => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    }
}

/// An icon on the desktop.
struct Shown {
    item: Proxy<'static>,
    menu: Proxy<'static>,
}

impl Shown {
    /// Its menu, opened: each entry's number, words, whether it can be clicked and whether it
    /// is there. A property that is not sent has the value the protocol gives it.
    fn entries(&self) -> Vec<(i32, String, bool, bool)> {
        let _: bool = self.menu.call("AboutToShow", &0i32).unwrap();
        // The numbers are those of the layout, as for a desktop: asked for the properties of
        // all entries, ksni 0.3.9 goes on with the first ones it gave.
        type Entry = (i32, HashMap<String, OwnedValue>, Vec<OwnedValue>);
        let (_, (_, _, top)): (u32, Entry) = self
            .menu
            .call("GetLayout", &(0i32, -1i32, Vec::<String>::new()))
            .unwrap();
        let mut ids = Vec::new();
        top.iter().for_each(|entry| numbers(entry, &mut ids));
        let all: Vec<(i32, HashMap<String, OwnedValue>)> = self
            .menu
            .call("GetGroupProperties", &(&ids, Vec::<String>::new()))
            .unwrap();
        assert_eq!(all.len(), ids.len());
        all.into_iter()
            .map(|(id, p)| {
                let is = |name: &str| p.get(name).is_none_or(|v| v.downcast_ref().unwrap());
                let label = p
                    .get("label")
                    .map_or_else(String::new, |v| v.downcast_ref().unwrap());
                (id, label, is("enabled"), is("visible"))
            })
            .collect()
    }

    /// The menu's words, but for its separator.
    fn words(&self) -> Vec<String> {
        let entries = self.entries().into_iter().map(|(_, label, ..)| label);
        entries.filter(|label| !label.is_empty()).collect()
    }

    /// Click the entry of the menu as it is now that says `label`.
    fn click(&self, label: &str) {
        assert!(self.press(self.opened_at(label)), "{label:?}");
    }

    /// The number of the entry that says `label`, in the menu as it is opened now.
    fn opened_at(&self, label: &str) -> i32 {
        let (id, ..) = self
            .entries()
            .into_iter()
            .find(|(_, l, ..)| l == label)
            .unwrap_or_else(|| panic!("no entry says {label:?}"));
        id
    }

    /// Click entry `id` of a menu that was opened before. Whether the menu still has it.
    fn press(&self, id: i32) -> bool {
        let click = &(id, "clicked", Value::from(0i32), 0u32);
        match self.menu.call::<_, _, ()>("Event", click) {
            Ok(()) => true,
            Err(e) if e.to_string().contains("id not found") => false,
            Err(e) => panic!("{e}"),
        }
    }
}

const SOON: Duration = Duration::from_secs(10);

#[test]
#[ignore = "needs dbus-daemon"]
fn the_icon_opens_the_window_shows_numbers_and_stops_the_node() {
    let session = Session::new("icon");
    let desktop = Desktop::on(&session);
    let fake = Arc::new(Mutex::new(Fake::new()));
    session.node(&fake);
    let heard = || fake.lock().unwrap().methods().to_vec();
    let mut program = session.icon();
    let icon = desktop.icon(SOON).expect("the icon is shown");

    // Its menu: the node's numbers, and nothing that a stranger wrote.
    let status = fake.lock().unwrap().answer(&Call::Status).unwrap();
    let status: StatusOk = serde_json::from_value(status).unwrap();
    assert!(status.seeding > 0 && status.downloading > 0 && status.failed > 0);
    let numbers = format!(
        "Your own node: Seeding {} · Downloading {} · Failed {}",
        status.seeding, status.downloading, status.failed
    );
    let (open, stop, now) = (
        "Open",
        "Stop node",
        "Stop seeding, downloading and publishing now",
    );
    assert_eq!(icon.words(), [open, &numbers, stop, now]);
    let shown: Vec<_> = icon.entries().into_iter().map(|e| (e.2, e.3)).collect();
    let (on, off) = ((true, true), (false, true));
    assert_eq!(shown, [on, off, on, on, on]);

    // With its menu closed it asks the node nothing, though it looks whether that is there.
    let before = heard();
    std::thread::sleep(Duration::from_secs(6));
    assert_eq!(heard(), before);

    // A click opens the window, with no option, and hands it the desktop's leave to come to
    // the front. While that window is open there is no second one.
    let token = |token: &str| {
        icon.item
            .call::<_, _, ()>("ProvideXdgActivationToken", &token)
            .unwrap();
    };
    let activate = || {
        icon.item
            .call::<_, _, ()>("Activate", &(0i32, 0i32))
            .unwrap();
    };
    let run = session.run_dir();
    let opened = || std::fs::read_to_string(run.join("opened")).unwrap_or_default();
    token("leave-1");
    activate();
    assert!(until(SOON, || opened() == "0 leave-1\n"), "{:?}", opened());
    let is_open = "The window is open";
    assert_eq!(icon.words(), [is_open, &numbers, stop, now]);
    assert!(!icon.entries()[0].2, "not to be clicked");
    activate();
    icon.click(is_open);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(opened(), "0 leave-1\n");

    // Closed, it can be opened again, from the menu too, and with no leave to hand over.
    std::fs::write(run.join("close"), "").unwrap();
    assert!(until(SOON, || icon.words()[0] == open));
    icon.click(open);
    assert!(
        until(SOON, || opened() == "0 leave-1\n0 \n"),
        "{:?}",
        opened()
    );
    assert!(until(SOON, || icon.words()[0] == open));

    // A window opened without the icon counts as well.
    let window = tray::window_opens(&run).unwrap();
    assert_eq!(icon.words()[0], is_open);
    drop(window);
    assert_eq!(icon.words()[0], open);

    // One icon at a time: another program ends at once, and this one stays.
    let mut second = session.icon();
    assert!(second.ended_within(SOON).unwrap().success());
    assert!(desktop.icon(Duration::ZERO).is_none());
    assert_eq!(icon.words()[0], open);

    // The node stopped from the menu: it says so, offers it no more, and ends once the node
    // has been gone for half a minute.
    icon.click(now);
    assert_eq!(heard().last(), Some(&"shutdown"));
    assert_eq!(icon.words()[1], "The node is not running");
    assert!(!icon.entries()[3].3, "nothing to stop");
    assert!(program.ended_within(Duration::from_secs(20)).is_none());
    let ended = program.ended_within(Duration::from_secs(30));
    assert!(ended.unwrap().success());
}

/// A method call as D-Bus writes it, with `flags` as they are given.
fn message(serial: u32, flags: u8, to: &str, path: &str, interface: &str, member: &str) -> Vec<u8> {
    let len = |s: usize| u32::try_from(s).unwrap().to_le_bytes();
    let mut fields = Vec::new();
    for (code, kind, value) in [
        (1u8, b'o', path),
        (2, b's', interface),
        (3, b's', member),
        (6, b's', to),
    ] {
        fields.resize(fields.len().next_multiple_of(8), 0);
        fields.extend([code, 1, kind, 0]);
        fields.extend(len(value.len()));
        fields.extend(value.as_bytes());
        fields.push(0);
    }
    let mut message = vec![b'l', 1, flags, 1];
    message.extend(len(0));
    message.extend(serial.to_le_bytes());
    message.extend(len(fields.len()));
    message.extend(fields);
    message.resize(message.len().next_multiple_of(8), 0);
    message
}

/// Another program of the session, which sends `name` one call with a flag that no version of
/// D-Bus has: zbus before 5.19.1 read nothing more once it got one (RUSTSEC-2026-0724). It is on
/// the bus until it is dropped.
fn strange_call(session: &Session, name: &str) -> UnixStream {
    let mut bus = UnixStream::connect(session.dir.join("bus")).unwrap();
    bus.set_read_timeout(Some(SOON)).unwrap();
    let uid = rustix::process::getuid().as_raw().to_string();
    let uid: String = uid.bytes().map(|b| format!("{b:02x}")).collect();
    bus.write_all(format!("\0AUTH EXTERNAL {uid}\r\n").as_bytes())
        .unwrap();
    let mut ok = [0u8; 3];
    bus.read_exact(&mut ok).unwrap();
    assert_eq!(&ok, b"OK ");
    bus.write_all(b"BEGIN\r\n").unwrap();
    let daemon = "org.freedesktop.DBus";
    bus.write_all(&message(
        1,
        0,
        daemon,
        "/org/freedesktop/DBus",
        daemon,
        "Hello",
    ))
    .unwrap();
    let peer = "org.freedesktop.DBus.Peer";
    bus.write_all(&message(2, 8, name, "/StatusNotifierItem", peer, "Ping"))
        .unwrap();
    bus
}

#[test]
#[ignore = "needs dbus-daemon"]
fn the_icon_stops_no_other_node_than_the_one_its_menu_showed() {
    let session = Session::new("other");
    let desktop = Desktop::on(&session);
    let fake = Arc::new(Mutex::new(Fake::new()));
    session.node(&fake);
    let _program = session.icon();
    let icon = desktop.icon(SOON).expect("the icon is shown");
    let asked = |method: &str| {
        let fake = fake.lock().unwrap();
        fake.methods().iter().filter(|m| **m == method).count()
    };
    let now = "Stop seeding, downloading and publishing now";
    let stop = icon.opened_at(now);
    // With the menu open, another node starts at the same socket.
    *fake.lock().unwrap() = Fake::new();
    assert!(icon.press(stop));
    // The click was dealt with once the icon has asked that one for its numbers.
    assert!(until(SOON, || asked("status") > 0));
    assert_eq!(asked("shutdown"), 0);
    // A click that was on its way while the menu came to be about yet another one.
    let stop = icon.opened_at(now);
    *fake.lock().unwrap() = Fake::new();
    icon.entries();
    assert!(asked("status") > 0);
    assert!(!icon.press(stop), "from the menu before");
    assert_eq!(asked("shutdown"), 0);
    // Shown its numbers, the next click is meant for it.
    icon.click(now);
    assert!(until(SOON, || asked("shutdown") == 1));
}

#[test]
#[ignore = "needs dbus-daemon"]
fn the_icon_says_when_the_node_did_not_confirm_that_it_stops() {
    let (stop, now) = ("Stop node", "Stop seeding, downloading and publishing now");
    let unconfirmed = "Stop node (the last try was not confirmed)";
    for (name, ends) in [("unconfirmed", false), ("unconfirmed-ends", true)] {
        let session = Session::new(name);
        let desktop = Desktop::on(&session);
        let service = session.run_dir().join("nutflixd/control.sock");
        let fake = Arc::new(Mutex::new(Fake::new()));
        session.node_at(&service, &fake);
        let _program = session.icon();
        let icon = desktop.icon(SOON).expect("the icon is shown");
        assert_eq!(icon.words()[2], stop);
        session.deaf.store(true, Ordering::SeqCst);
        icon.click(now);
        assert!(until(SOON, || icon.words()[2] == unconfirmed));
        session.deaf.store(false, Ordering::SeqCst);
        // It is said of that node alone, and still is once another was told to stop and did,
        // be it one with the same key. A click meant for the one does not reach the other.
        let late = icon.opened_at(now);
        session.node(&if ends { Arc::default() } else { fake.clone() });
        let own = icon.words();
        assert!(!icon.press(late), "from the menu before");
        assert!(own[1].starts_with("Your own node: "), "{own:?}");
        assert_eq!(own[2], stop);
        // Unless it ended while the menu was about the other: it is not said of it once it
        // runs again.
        if ends {
            let mut other = Client::connect(&service).unwrap();
            other.call(&Call::Shutdown).unwrap();
            assert!(until(SOON, || !socket::listens(&service)));
            icon.words();
            std::fs::remove_file(&service).unwrap();
            session.node_at(&service, &fake);
        }
        icon.click(now);
        assert!(until(SOON, || icon.words()[1].starts_with("The service node: ")));
        assert_eq!(icon.words()[2], if ends { stop } else { unconfirmed });
        // It can be tried again.
        icon.click(now);
        assert!(until(SOON, || icon.words()[1] == "The node is not running"));
    }
}

#[test]
#[ignore = "needs dbus-daemon"]
fn the_icon_says_which_node_it_is_about_and_a_dead_one_hides_no_other() {
    let session = Session::new("which");
    let desktop = Desktop::on(&session);
    // The own node was killed and left its socket's file behind; the service node runs.
    drop(UnixListener::bind(session.own()).unwrap());
    let service = session.run_dir().join("nutflixd/control.sock");
    session.node_at(&service, &Arc::new(Mutex::new(Fake::new())));
    let _program = session.icon();
    let icon = desktop.icon(SOON).expect("the icon is shown");
    let line = || icon.words().swap_remove(1);
    assert!(
        line().starts_with("The service node: Seeding "),
        "{}",
        line()
    );
    // The own node is started, by a window say: a window opened now would show that one.
    std::fs::remove_file(session.own()).unwrap();
    session.node(&Arc::new(Mutex::new(Fake::new())));
    assert!(line().starts_with("Your own node: Seeding "), "{}", line());
}

/// Another program's strange call does not cut the icon off from the bus. One that is cut off does
/// not stay there, dead: it goes, and the next one is let in.
#[test]
#[ignore = "needs dbus-daemon"]
fn an_icon_cut_off_from_the_bus_ends() {
    let session = Session::new("cut-off");
    session.node(&Arc::new(Mutex::new(Fake::new())));
    let desktop = Desktop::on(&session);
    // The program's own connection, and the one its icon has.
    for (cut, wire) in ["own", "icon"].into_iter().enumerate() {
        let (address, connections) = session.wire(wire);
        let mut program = session.icon_on(&address, Stdio::piped());
        let icon = desktop.icon(SOON).expect("the icon is shown");
        assert_eq!(icon.words()[0], "Open");
        let names = ["pro.sovtech.NutflixTray", icon.item.destination().as_str()];
        let _others = names.map(|name| strange_call(&session, name));
        assert!(program.ended_within(Duration::from_secs(12)).is_none());
        assert_eq!(icon.words()[0], "Open", "it still answers");
        let connections = connections.lock().unwrap();
        assert_eq!(connections.len(), names.len());
        connections[cut].shutdown(Shutdown::Both).unwrap();
        let ended = program.ended_within(Duration::from_secs(25));
        assert!(ended.expect("it ends").success());
        let mut said = String::new();
        let mut complaints = program.0.stderr.take().unwrap();
        complaints.read_to_string(&mut said).unwrap();
        assert_eq!(said, "");
    }
}

/// Nothing keeps it running once the session's bus, or the desktop's tray, is gone for good.
#[test]
#[ignore = "needs dbus-daemon"]
fn it_ends_with_the_session_and_where_no_icon_can_be_shown() {
    let mut session = Session::new("ends");
    let fake = Arc::new(Mutex::new(Fake::new()));
    session.node(&fake);

    // No tray on this desktop.
    let mut program = session.icon();
    let ended = program.ended_within(SOON);
    assert_eq!(ended.unwrap().code(), Some(1));

    // The desktop's tray goes, and is back before long: so is the icon. It goes before it has
    // said that it took the icon, then once it has it, then as the icon comes back to it.
    let slow = Duration::from_secs(2);
    let mut desktop = Desktop::answering_in(slow, &session);
    let mut program = session.icon();
    assert!(desktop.icon(SOON).is_some());
    for answers_in in [Duration::ZERO, slow, Duration::ZERO] {
        let Desktop { bus, .. } = desktop;
        bus.close().unwrap();
        assert!(program.ended_within(Duration::from_secs(7)).is_none());
        desktop = Desktop::answering_in(answers_in, &session);
        assert!(desktop.icon(SOON).is_some(), "the icon is shown again");
    }

    // The desktop's tray goes for good, as when the session ends while the bus stays.
    let Desktop { bus, .. } = desktop;
    bus.close().unwrap();
    assert!(program.ended_within(Duration::from_secs(20)).is_none());
    let ended = program.ended_within(Duration::from_secs(30));
    assert!(ended.unwrap().success());

    // The bus goes.
    let desktop = Desktop::on(&session);
    let mut program = session.icon();
    assert!(desktop.icon(SOON).is_some());
    session.bus.0.kill().unwrap();
    assert!(program.ended_within(SOON).unwrap().success());
}
