//! The window: a title bar it draws itself, five tabs, and a line of notices at its foot.
//!
//! Drawing never waits on the node. What a click asks for goes into an outbox; after each
//! frame the outbox goes to the worker ([`crate::worker`]), and answers come back as
//! messages that [`State::reduce`] applies at the start of the next frame. Videos to add are
//! asked for one at a time: the node looks for each for up to a minute, and answers nothing
//! else from this window meanwhile.

use std::collections::{BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use eframe::egui::{self, Id, RichText, Sense, ViewportCommand, text_edit::TextEditState};

use crate::fake::Fake;
use crate::harden::Hardened;
use crate::proto::{self, Call, VideoRef, cap};
use crate::sandbox::Sandbox;
use crate::state::{Conn, State};
use crate::worker::{Connect, Link, Worker};
use crate::{lookup, node, publish, screens, socket, text};

/// The node this window is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// A socket named on the command line (`--socket`), such as one `ssh -L` forwards.
    Socket(PathBuf),
    /// The service node's socket, `$XDG_RUNTIME_DIR/nutflixd/control.sock`.
    Service(PathBuf),
    /// The app's own node, whose socket is in the app's state directory.
    Own(PathBuf),
    /// A node in memory (`--demo`).
    Demo,
}

impl Target {
    /// What the Overview calls it.
    pub fn label(&self) -> String {
        match self {
            Self::Socket(p) => format!("the node at {}", text::line(&p.display().to_string(), 120)),
            Self::Service(_) => "the service node".into(),
            Self::Own(_) => "your own node".into(),
            Self::Demo => "a demonstration node in memory".into(),
        }
    }

    /// The node to show when none is named: the own node if it is running, else the
    /// service node if its socket is in `runtime` (`$XDG_RUNTIME_DIR`), else the own node,
    /// to start. `app` is the own node's directory ([`node::app_path`]); it is made and
    /// checked only once the own node is the one picked, so a state directory that cannot be
    /// made never hides the service node.
    pub fn pick(app: Result<PathBuf, String>, runtime: Option<&Path>) -> Result<Self, String> {
        if let Some(service @ Self::Service(_)) = Self::up(app.as_deref().ok(), runtime) {
            return Ok(service);
        }
        let app = app?;
        node::prepare(&app)?;
        Ok(Self::Own(app))
    }

    /// The node to show when none is named, if there is one: the own node (`app` is its
    /// directory) if it listens, since one that was killed leaves its socket's file behind, else
    /// the service node if its socket is there.
    pub fn up(app: Option<&Path>, runtime: Option<&Path>) -> Option<Self> {
        if let Some(app) = app.filter(|app| socket::listens(&node::socket(app))) {
            return Some(Self::Own(app.to_owned()));
        }
        let run = runtime.filter(|p| p.is_absolute())?;
        let service = run.join("nutflixd").join("control.sock");
        service.exists().then_some(Self::Service(service))
    }

    /// Its control socket; the node in memory has none.
    pub fn socket(&self) -> Option<PathBuf> {
        match self {
            Self::Socket(p) | Self::Service(p) => Some(p.clone()),
            Self::Own(app) => Some(node::socket(app)),
            Self::Demo => None,
        }
    }

    /// Whether its command line may name videos (`--seed`, `--fetch`, `--pull`), which its
    /// seeding switch does not reach. The own node's never does; the socket does not say.
    pub fn may_name_videos(&self) -> bool {
        matches!(self, Self::Socket(_) | Self::Service(_))
    }

    /// How the worker connects to it.
    pub fn connect(&self) -> Connect {
        match self {
            Self::Socket(p) | Self::Service(p) => {
                let p = p.clone();
                Box::new(move || Ok(Box::new(socket::Client::connect(&p)?) as Box<dyn Link>))
            }
            Self::Own(app) => {
                let p = node::socket(app);
                Box::new(move || Ok(Box::new(socket::Client::connect(&p)?) as Box<dyn Link>))
            }
            Self::Demo => {
                let fake = Arc::new(Mutex::new(Fake::new()));
                Box::new(move || Fake::connect(&fake))
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Overview,
    Library,
    Publish,
    Options,
    Wallet,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Filter {
    All,
    Downloading,
    Seeding,
    Paused,
}

/// The removal being confirmed.
#[derive(Debug, Clone)]
pub struct Confirm {
    pub a: String,
    pub title: String,
    pub published: bool,
    pub held: u64,
    pub delete_files: bool,
}

/// The Options form, as edited and as the node last said.
#[derive(Debug, Clone, Default)]
pub struct Form {
    pub relays: String,
    pub iroh_relays: String,
    pub cap_gib: String,
    pub seeding: bool,
    /// The settings the form was filled from.
    pub from: Option<crate::proto::Settings>,
}

/// The own node's first start.
#[derive(Debug, Clone, Default)]
pub struct StartForm {
    pub store: String,
    pub relays: String,
    pub error: Option<String>,
    /// Started from this window and not up yet. Through it the window learns if the node ended
    /// before that.
    pub launched: Option<node::Launched>,
}

/// How large the window opens, in points: the library's table fits.
pub const SIZE: [f32; 2] = [1070.0, 640.0];

pub struct App {
    pub target: Target,
    pub state: State,
    pub hardened: Hardened,
    pub tab: Tab,
    pub filter: Filter,
    /// What is being typed into Add: a video's address, or a creator's npub.
    pub add: String,
    /// The network typed beside an npub, once it was changed.
    pub network: Option<String>,
    /// The videos ticked in what a lookup found, by address.
    pub picked: BTreeSet<String>,
    /// The videos still to be added, in this order, by address.
    pub queue: VecDeque<String>,
    pub confirm: Option<Confirm>,
    pub confirm_stop: bool,
    pub form: Form,
    pub publish: publish::Form,
    pub start: StartForm,
    /// Set once the own node is up that this window offered to start: the program is then to
    /// close this window and start itself again, to show that node from inside its sandbox.
    /// `None` where no other window could open.
    pub again: Option<Arc<AtomicBool>>,
    /// A secret key was typed or pasted, and a part of it may still be in a field: until none
    /// is, no field keeps what undo would bring back.
    key_typed: bool,
    worker: Option<Worker>,
    outbox: Vec<Call>,
    /// What was sent with no worker (tests).
    sent: Vec<Call>,
}

impl App {
    /// The window for `target`, its worker started, but where it only offers to start a node.
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        target: Target,
        hardened: Hardened,
        again: Option<Arc<AtomicBool>>,
    ) -> Self {
        crate::theme::install(&cc.egui_ctx);
        let ctx = cc.egui_ctx.clone();
        let mut app = Self::detached(target, hardened);
        if app.only_offers().is_none() {
            let wake = move || ctx.request_repaint();
            app.worker = Some(Worker::spawn(app.target.connect(), wake));
        }
        app.again = again;
        app
    }

    /// The own node's directory, when this window only offers to start that node: outside a
    /// sandbox it shows none, and inside one it can start none (ADR 0113, decision 10).
    pub fn only_offers(&self) -> Option<&Path> {
        match &self.target {
            Target::Own(dir) if self.hardened.sandbox == Sandbox::Off => Some(dir),
            _ => None,
        }
    }

    /// The window over `target`, its worker started: `wake` is called when that has news.
    pub fn attached(target: Target, hardened: Hardened, wake: impl Fn() + Send + 'static) -> Self {
        let worker = Worker::spawn(target.connect(), wake);
        let mut app = Self::detached(target, hardened);
        app.worker = Some(worker);
        app
    }

    /// The window with no worker: what it sends is kept ([`App::take_sent`]) and messages
    /// are given to [`State::reduce`] by hand. For tests.
    pub fn detached(target: Target, hardened: Hardened) -> Self {
        let mut start = StartForm::default();
        if let Target::Own(app) = &target
            && hardened.sandbox == Sandbox::Off
        {
            match node::load(app) {
                Some(setup) => {
                    start.store = setup.store.display().to_string();
                    start.relays = setup.relays.join("\n");
                }
                None => {
                    start.store = default_store().display().to_string();
                }
            }
        }
        Self {
            target,
            state: State::new(),
            hardened,
            tab: Tab::Overview,
            filter: Filter::All,
            add: String::new(),
            network: None,
            picked: BTreeSet::new(),
            queue: VecDeque::new(),
            confirm: None,
            confirm_stop: false,
            form: Form::default(),
            publish: publish::Form::default(),
            start,
            again: Some(Arc::default()),
            key_typed: false,
            worker: None,
            outbox: Vec::new(),
            sent: Vec::new(),
        }
    }

    /// Ask the node for `call` once this frame is drawn.
    pub fn send(&mut self, call: Call) {
        self.outbox.push(call);
    }

    /// What a detached window has sent.
    pub fn take_sent(&mut self) -> Vec<Call> {
        std::mem::take(&mut self.sent)
    }

    /// Take what the worker has to say.
    fn news(&mut self) {
        if let Some(w) = &self.worker {
            for msg in w.drain() {
                self.state.reduce(msg);
            }
        }
        if let Some(a) = self.state.unsent.take() {
            self.queue.push_front(a);
        }
        if std::mem::take(&mut self.state.moved) {
            self.moved();
        }
        self.publish.take_up(&mut self.state);
    }

    /// Another node answers now: nothing meant for the one before goes to it unasked.
    fn moved(&mut self) {
        if !self.queue.is_empty() {
            let said = format!(
                "Another node answers here now: {} still to be added to the one before it will not be asked for",
                text::count(self.queue.len(), "video")
            );
            self.state.notice(said, true);
        }
        self.queue.clear();
        self.picked.clear();
        // Nor is a question that was put for the other answered for this one.
        self.confirm = None;
        self.confirm_stop = false;
        self.publish.confirm = None;
        self.publish.confirm_key = false;
        self.form = Form::default();
    }

    /// Send what was asked for, and the next video to add once the node has answered for the
    /// one before it, unless they wait for something more ([`State::adds_wait`]).
    fn dispatch(&mut self) {
        if self.state.offers(cap::LIBRARY)
            && self.state.adding().is_none()
            && self.state.adds_wait().is_none()
            && !self.outbox.contains(&Call::Shutdown)
            && let Some(a) = self.queue.pop_front()
        {
            self.send(Call::Add(VideoRef { a }));
        }
        for call in std::mem::take(&mut self.outbox) {
            self.state.begin(&call);
            match &self.worker {
                Some(w) => w.send(call),
                None => self.sent.push(call),
            }
        }
    }

    /// What goes on with no frame to draw, as while the window is hidden: the worker's news,
    /// and the rest of the videos to add.
    pub fn step(&mut self) {
        self.news();
        self.dispatch();
    }

    /// Whether a field holds what is, or may be, a secret key.
    fn holds_secret(&self) -> bool {
        lookup::may_be_secret(&self.add)
            || self.network.as_deref().is_some_and(proto::holds_key)
            || self.publish.holds_secret()
            || self
                .options_and_start()
                .into_iter()
                .any(proto::holds_nsec_text)
    }

    /// Whether a field may hold what is left of a secret key.
    fn holds_part(&self) -> bool {
        [Some(self.add.as_str()), self.network.as_deref()]
            .into_iter()
            .flatten()
            .chain(self.publish.fields())
            .chain(self.options_and_start())
            .any(lookup::may_be_part)
    }

    fn options_and_start(&self) -> [&str; 5] {
        let (options, start) = (&self.form, &self.start);
        [
            &options.relays,
            &options.iroh_relays,
            &options.cap_gib,
            &start.store,
            &start.relays,
        ]
    }

    /// Undo would bring a secret key back after it was refused, or deleted by hand: from the
    /// frame one came in until nothing of it is left, no field keeps an undo history.
    fn forget_secrets(&mut self, ctx: &egui::Context) {
        self.key_typed |= self.holds_secret();
        if !self.key_typed {
            return;
        }
        ctx.data_mut(|d| {
            for field in d.iter_mut_temp_by_type::<TextEditState>() {
                field.clear_undoer();
            }
        });
        self.key_typed = self.holds_secret() || self.holds_part();
    }

    /// One frame: take the worker's news, draw, send what the frame asked for.
    pub fn draw(&mut self, ui: &mut egui::Ui) {
        self.news();
        // Seen here as well as after the frame: a click in it may empty the field, and an undo
        // in it may take back what was pasted.
        self.key_typed |= self.holds_secret() || secret_came_in(ui.ctx());
        egui::Panel::top("title").show(ui, |ui| self.title_bar(ui));
        egui::Panel::bottom("foot").show(ui, |ui| self.foot(ui));
        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    if let Some(dir) = self.only_offers().map(Path::to_owned) {
                        return screens::offer(self, ui, &dir);
                    }
                    match self.tab {
                        Tab::Overview => screens::overview(self, ui),
                        Tab::Library => screens::library(self, ui),
                        Tab::Publish => publish::screen(self, ui),
                        Tab::Options => screens::options(self, ui),
                        Tab::Wallet => screens::wallet(self, ui),
                    }
                });
        });
        screens::dialogs(self, ui.ctx());
        publish::dialogs(self, ui.ctx());
        self.forget_secrets(ui.ctx());
        self.dispatch();
    }

    fn title_bar(&mut self, ui: &mut egui::Ui) {
        // The whole bar moves the window; what is drawn on it after this takes its own clicks.
        let bar = ui.interact(
            ui.max_rect(),
            Id::unique("title-drag"),
            Sense::click_and_drag(),
        );
        if bar.drag_started() {
            ui.ctx().send_viewport_cmd(ViewportCommand::StartDrag);
        }
        if bar.double_clicked() {
            let max = ui.ctx().input(|i| i.viewport().maximized.unwrap_or(false));
            ui.ctx().send_viewport_cmd(ViewportCommand::Maximized(!max));
        }
        ui.horizontal(|ui| {
            ui.label(RichText::new("Nutflix Manager").strong());
            let shows_a_node = self.only_offers().is_none();
            if shows_a_node {
                ui.separator();
                for (tab, name) in [
                    (Tab::Overview, "Overview"),
                    (Tab::Library, "Library"),
                    (Tab::Publish, "Publish"),
                    (Tab::Options, "Options"),
                    (Tab::Wallet, "Wallet"),
                ] {
                    ui.selectable_value(&mut self.tab, tab, name);
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("×").on_hover_text("Close the window").clicked() {
                    ui.ctx().send_viewport_cmd(ViewportCommand::Close);
                }
                if ui.button("–").on_hover_text("Minimize").clicked() {
                    ui.ctx().send_viewport_cmd(ViewportCommand::Minimized(true));
                }
                if !shows_a_node {
                    return;
                }
                let (dot, text) = match self.state.conn() {
                    Conn::Up => (egui::Color32::from_rgb(60, 170, 90), "connected"),
                    Conn::Connecting => (egui::Color32::GRAY, "connecting"),
                    Conn::Down(_) => (egui::Color32::from_rgb(200, 80, 60), "not connected"),
                };
                ui.label(RichText::new(text).weak());
                ui.label(RichText::new("●").color(dot));
            });
        });
    }

    fn foot(&mut self, ui: &mut egui::Ui) {
        let said = match self.state.notices.back() {
            Some(n) if n.bad => RichText::new(&n.text).color(ui.visuals().error_fg_color),
            Some(n) => RichText::new(&n.text),
            None => RichText::new("Ready").weak(),
        };
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                resize_grip(ui);
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    // One line: a longer one ends in "…", and is whole under the pointer.
                    ui.add(egui::Label::new(said).truncate());
                });
            });
        });
    }
}

impl eframe::App for App {
    /// Called while the window is hidden, too, when the worker has news.
    fn logic(&mut self, _ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.step();
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.draw(ui);
    }
}

/// Whether what is, or may be, a secret key came in with this frame, pasted or at one stroke.
fn secret_came_in(ctx: &egui::Context) -> bool {
    ctx.input(|i| {
        i.events.iter().any(|event| match event {
            egui::Event::Paste(s) | egui::Event::Text(s) => lookup::may_be_secret(s),
            egui::Event::Ime(egui::ImeEvent::Commit(s)) => lookup::may_be_secret(s),
            _ => false,
        })
    })
}

/// Where the own node keeps videos unless told otherwise: `~/Videos/nfx`.
fn default_store() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|h| h.is_absolute())
        .unwrap_or_else(|| PathBuf::from("/"))
        .join("Videos")
        .join("nfx")
}

/// A corner to resize the window by: it has no frame of the system's to drag.
fn resize_grip(ui: &mut egui::Ui) {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(14.0, 14.0), Sense::drag());
    if response.drag_started() {
        ui.ctx().send_viewport_cmd(ViewportCommand::BeginResize(
            egui::viewport::ResizeDirection::SouthEast,
        ));
    }
    let stroke = ui.visuals().widgets.noninteractive.fg_stroke;
    let p = ui.painter();
    for k in [4.0, 8.0, 12.0] {
        p.line_segment(
            [
                egui::pos2(rect.right() - k, rect.bottom()),
                egui::pos2(rect.right(), rect.bottom() - k),
            ],
            stroke,
        );
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;
    use std::os::unix::net::UnixListener;

    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("nutflix-manager-app-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn a_state_directory_that_cannot_be_made_does_not_hide_the_service_node() {
        let d = scratch("pick-service");
        // Under a file: no one can make it, root included.
        std::fs::write(d.join("file"), b"").unwrap();
        let app = d.join("file").join("state").join("nutflix-manager");
        let run = d.join("run");
        std::fs::create_dir_all(run.join("nutflixd")).unwrap();
        let service = run.join("nutflixd").join("control.sock");
        let _listening = UnixListener::bind(&service).unwrap();
        assert_eq!(
            Target::pick(Ok(app.clone()), Some(run.as_path())),
            Ok(Target::Service(service))
        );
        assert!(!app.exists());
        // With no service node either, the own node is picked and its directory is refused.
        let nothing = d.join("nothing");
        assert!(Target::pick(Ok(app.clone()), Some(nothing.as_path())).is_err());
        // As it is with no state directory at all.
        assert_eq!(
            Target::pick(Err("no HOME".into()), Some(nothing.as_path())),
            Err("no HOME".into())
        );
        assert!(matches!(
            Target::pick(Err("no HOME".into()), Some(run.as_path())),
            Ok(Target::Service(_))
        ));
        // A relative runtime directory is not looked in.
        assert!(Target::pick(Ok(app), Some(Path::new("run"))).is_err());
    }

    #[test]
    fn the_own_node_comes_first_and_its_directory_is_made_private_when_picked() {
        let d = scratch("pick-own");
        let app = d.join("state").join("nutflix-manager");
        let run = d.join("run");
        std::fs::create_dir_all(run.join("nutflixd")).unwrap();
        // Nothing running: the own node, to start, its directory made 0700.
        assert_eq!(
            Target::pick(Ok(app.clone()), Some(d.join("none").as_path())),
            Ok(Target::Own(app.clone()))
        );
        let mode = std::fs::metadata(&app).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        // It runs: the own node, before the service node.
        let service = run.join("nutflixd").join("control.sock");
        let _service = UnixListener::bind(&service).unwrap();
        node::private_dir(&app.join("run")).unwrap();
        let own = UnixListener::bind(node::socket(&app)).unwrap();
        assert_eq!(
            Target::pick(Ok(app.clone()), Some(run.as_path())),
            Ok(Target::Own(app.clone()))
        );
        // And a directory others can reach is still refused.
        std::fs::set_permissions(&app, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(Target::pick(Ok(app.clone()), Some(run.as_path())).is_err());
        // Killed, it leaves its socket's file behind, which does not hide the service node.
        drop(own);
        // A test beside this one that starts a program gives it a copy of the socket until that
        // program runs.
        for _ in 0..1000 {
            if !socket::listens(&node::socket(&app)) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(node::socket(&app).exists());
        assert_eq!(
            Target::pick(Ok(app), Some(run.as_path())),
            Ok(Target::Service(service))
        );
    }

    /// It is there, and its window then says why it is not reached.
    #[test]
    fn an_own_node_that_may_not_be_written_to_is_not_passed_over() {
        use rustix::thread::{CapabilitySet, capabilities, set_capabilities};
        let d = scratch("pick-shut");
        let app = d.join("state").join("nutflix-manager");
        let run = d.join("run");
        std::fs::create_dir_all(run.join("nutflixd")).unwrap();
        let _service = UnixListener::bind(run.join("nutflixd").join("control.sock")).unwrap();
        node::prepare(&app).unwrap();
        node::private_dir(&app.join("run")).unwrap();
        let _own = UnixListener::bind(node::socket(&app)).unwrap();
        let read_only = std::fs::Permissions::from_mode(0o400);
        std::fs::set_permissions(node::socket(&app), read_only).unwrap();
        let picked = std::thread::scope(|s| {
            let pick = s.spawn(|| {
                // Where the tests run as root, no file's mode holds until this is given up.
                let mut mine = capabilities(None).unwrap();
                mine.effective.remove(CapabilitySet::DAC_OVERRIDE);
                set_capabilities(None, mine).unwrap();
                Target::pick(Ok(app.clone()), Some(run.as_path()))
            });
            pick.join().unwrap()
        });
        assert_eq!(picked, Ok(Target::Own(app)));
    }
}
