//! The window over real nodes, as `crates/manager/e2e.sh` runs it: drawn headless with its own
//! worker and socket, over `nutflixd` processes that share a relay on the loopback. Ignored
//! otherwise: it needs the node's program and a package.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use eframe::egui;
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable as _;
use nutflix_manager::app::{App, Target};
use nutflix_manager::harden::Hardened;
use nutflix_manager::state::{Conn, NETWORK, Notice, Offer, Published, Row};
use nutflix_manager::{proto, theme};
use rustix::process::{Pid, Signal, kill_process};

/// A `nutflixd` of this test's, killed when the test ends. When that is a failure, its log is
/// shown.
struct Node {
    name: &'static str,
    child: Child,
    log: PathBuf,
}

impl Node {
    fn start(bin: &Path, work: &Path, name: &'static str, args: &[&str]) -> Self {
        let dir = work.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("log");
        let child = Command::new(bin)
            .arg("run")
            .arg("--store")
            .arg(dir.join("store"))
            .arg("--state")
            .arg(dir.join("state"))
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log).unwrap())
            .spawn()
            .unwrap();
        Self { name, child, log }
    }

    /// What follows `start` in the first line of its log that begins so, once there is one.
    fn says(&self, start: &str) -> String {
        let by = Instant::now() + Duration::from_secs(30);
        loop {
            let log = std::fs::read_to_string(&self.log).unwrap_or_default();
            if let Some(rest) = log.lines().find_map(|l| l.strip_prefix(start)) {
                return rest.trim().to_owned();
            }
            assert!(Instant::now() < by, "{} never said {start:?}", self.name);
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn signal(&self, signal: Signal) {
        kill_process(Pid::from_child(&self.child), signal).unwrap();
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if std::thread::panicking() {
            let log = std::fs::read_to_string(&self.log).unwrap_or_default();
            eprintln!("--- the log of {}\n{log}", self.name);
        }
    }
}

type Window = Harness<'static, App>;

/// The window attached to the node whose control socket is `socket`.
fn window(socket: &str) -> Window {
    let app = App::attached(Target::Socket(socket.into()), Hardened::default(), || {});
    Harness::builder()
        .with_size(egui::vec2(1100.0, 760.0))
        .with_context_setup(theme::install)
        .build_ui_state(|ui, app: &mut App| app.draw(ui), app)
}

/// Draw `h` until `want` holds, `secs` seconds at most.
fn until(h: &mut Window, secs: u64, what: &str, want: impl Fn(&App) -> bool) {
    let by = Instant::now() + Duration::from_secs(secs);
    loop {
        h.step();
        if want(h.state()) {
            // Once more, so that what is there now is drawn.
            h.step();
            return;
        }
        let s = &h.state().state;
        assert!(
            Instant::now() < by,
            "{what}: {:?}, {:?}, {:?}",
            s.conn(),
            s.notices,
            s.rows
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Click `name`: the last one drawn, which is a dialog's while one is open.
fn click(h: &mut Window, name: &str) {
    h.get_all_by_label(name).last().unwrap().click();
    h.step();
    h.step();
}

/// Look `npub` up from the window's Library, and return the one video that has.
fn look_up(h: &mut Window, npub: &str) -> Offer {
    click(h, "Library");
    h.state_mut().add = npub.to_owned();
    h.step();
    click(h, "Look up");
    until(h, 30, "the lookup", |w| w.state.creator.is_some());
    let c = h.state().state.creator.clone().unwrap();
    assert_eq!((c.next, c.incomplete), (None, false));
    let [video] = c.videos.as_slice() else {
        panic!("{:?}", c.videos);
    };
    video.clone()
}

/// Stop the window's node from the window, which never lost its connection until then.
fn stop(h: &mut Window) {
    let s = &h.state().state;
    assert_eq!(s.conn(), &Conn::Up);
    let lost = |n: &Notice| n.text.contains("connection was lost");
    assert!(!s.notices.iter().any(lost), "{:?}", s.notices);
    click(h, "Overview");
    click(h, "Stop node…");
    click(h, "Stop node");
    until(h, 30, "stopped", |w| !w.state.up());
}

fn given(name: &str) -> PathBuf {
    let value = std::env::var_os(name);
    PathBuf::from(value.unwrap_or_else(|| panic!("{name} is not set: run crates/manager/e2e.sh")))
}

#[test]
#[ignore = "needs nutflixd and a package: crates/manager/e2e.sh"]
fn a_video_is_published_on_one_node_and_found_downloaded_and_removed_on_another() {
    const TITLE: &str = "An end to end clip";
    let bin = given("NUTFLIX_E2E_NODE");
    let package = given("NUTFLIX_E2E_PACKAGE");
    let work = given("NUTFLIX_E2E_WORK");

    // Two relays, and two nodes with a window each. The one that publishes has both relays.
    let relay = |name| {
        let args = ["--embed-relay", "127.0.0.1:0", "--namespace", NETWORK];
        let node = Node::start(&bin, &work, name, &args);
        let url = node.says("embedded relay: ");
        (node, url)
    };
    let (_first, first) = relay("relay");
    let (silent, second) = relay("silent-relay");
    let start = |name: &'static str, relays: &[&str]| {
        let key = work.join(format!("{name}.key"));
        let made = Command::new(&bin).args(["key", "new"]).arg(&key).output();
        assert!(made.unwrap().status.success());
        let socket = work.join(name).join("run").join("control.sock");
        let (key, socket) = (key.to_str().unwrap(), socket.to_str().unwrap().to_owned());
        let mut args = vec!["--key", key, "--control", socket.as_str()];
        args.push("--control-allow-shutdown");
        for url in relays {
            args.extend(["--relay", *url]);
        }
        let node = Node::start(&bin, &work, name, &args);
        node.says("control: ");
        let mut h = window(&socket);
        let connected = relays.len() as u32;
        until(&mut h, 30, "connected", |w| {
            w.state.up()
                && w.state
                    .status
                    .is_some_and(|s| s.relays_connected == connected)
        });
        (node, h)
    };
    let (_publisher, mut a) = start("publisher", &[&first, &second]);
    let (_library, mut b) = start("library", &[&first]);

    // A key is made on the first node, and the package published under it. One relay takes the
    // video and never says so, which keeps the node at it past the window's own wait: the
    // window leaves it to the node and goes on.
    click(&mut a, "Publish");
    until(&mut a, 10, "the keys", |w| w.state.keys.is_some());
    click(&mut a, "New key…");
    click(&mut a, "Make key");
    until(&mut a, 10, "the new key", |w| w.publish.key.is_some());
    let npub = a.state().publish.key.clone().unwrap();
    let form = &mut a.state_mut().publish;
    form.package = package.to_str().unwrap().to_owned();
    form.title = TITLE.into();
    form.tags = "#Test".into();
    a.step();
    silent.signal(Signal::STOP);
    click(&mut a, "Publish…");
    let sent = Instant::now();
    click(&mut a, "Publish");
    // Left to the node, over a second connection the node says that it is at it.
    until(&mut a, 60, "at the publish", |w| w.state.at_publish);
    a.get_by_label_contains("You can close this window meanwhile");
    until(&mut a, 60, "the publish", |w| w.state.published.is_some());
    assert!(
        sent.elapsed() > nutflix_manager::socket::PUBLISH_REPLY,
        "the node was not at it long enough to be left to it: {:?}",
        sent.elapsed()
    );
    silent.signal(Signal::CONT);
    let out = a.state().state.published.clone();
    let Some(Published::Out {
        a: address,
        relays: 1,
    }) = out
    else {
        panic!("{out:?}");
    };
    a.get_by_label_contains("1 relay took it.");
    assert_eq!(a.state().state.conn(), &Conn::Up);
    until(&mut a, 30, "seeded by its publisher", |w| {
        w.state
            .rows
            .iter()
            .any(|r| r.a == address && r.published && r.seeding())
    });

    // The second node finds it by the creator's npub, downloads it whole and seeds it.
    let found = look_up(&mut b, &npub);
    assert_eq!(
        (found.a.as_str(), found.title.as_str()),
        (address.as_str(), TITLE)
    );
    assert!(!found.held && found.day.is_some());
    click(&mut b, TITLE);
    click(&mut b, "Download and seed (1)");
    until(&mut b, 90, "downloaded and seeded", |w| {
        let whole = |r: &Row| r.size > 0 && r.held == r.size;
        w.state
            .rows
            .iter()
            .any(|r| r.a == address && r.seeding() && whole(r))
    });
    b.get_by_label_contains("in your library");
    let store = work.join("library").join("store");
    let files = || std::fs::read_dir(&store).unwrap().count();
    let held = files();

    // Removed with its files.
    click(&mut b, "Close");
    click(&mut b, "Remove…");
    b.get_by_label_contains("Also delete its files").click();
    b.step();
    click(&mut b, "Remove");
    until(&mut b, 30, "removed", |w| w.state.rows.is_empty());
    assert!(files() < held, "{held} files before and {} after", files());

    // Nobody seeds it once its publisher has stopped. The node says so at the very end of its own
    // wait, and the window is still there to hear it.
    stop(&mut a);
    let found = look_up(&mut b, &npub);
    assert!(!found.held);
    let asked = Instant::now();
    click(&mut b, TITLE);
    click(&mut b, "Download and seed (1)");
    let why = |w: &App| {
        let found = w.state.creator.as_ref();
        found.and_then(|c| c.videos[0].refused.clone())
    };
    let wait = proto::ADD_SECS + 30;
    until(&mut b, wait, "told that nobody seeds it", |w| {
        why(w).is_some()
    });
    let said = why(b.state()).unwrap();
    let after = asked.elapsed();
    assert_eq!(said, "no relay or seeder answered in time", "{after:?}");
    // It looked for it all the while, and did not refuse it out of hand.
    assert!(after >= Duration::from_secs(proto::ADD_SECS), "{after:?}");
    stop(&mut b);
}
