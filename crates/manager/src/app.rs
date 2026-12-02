//! The window: a title bar it draws itself, four tabs, and a line of notices at its foot.
//!
//! Drawing never waits on the node. What a click asks for goes into an outbox; after each
//! frame the outbox goes to the worker ([`crate::worker`]), and answers come back as
//! messages that [`State::reduce`] applies at the start of the next frame.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use eframe::egui::{self, Id, RichText, Sense, ViewportCommand};

use crate::fake::Fake;
use crate::harden::Hardened;
use crate::node;
use crate::proto::Call;
use crate::screens;
use crate::socket;
use crate::state::{Conn, State};
use crate::worker::{Connect, Link, Worker};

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
            Self::Socket(p) => format!(
                "the node at {}",
                crate::text::line(&p.display().to_string(), 120)
            ),
            Self::Service(_) => "the service node".into(),
            Self::Own(_) => "your own node".into(),
            Self::Demo => "a demonstration node in memory".into(),
        }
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
    /// Started from this window; the worker attaches once its socket is up.
    pub started: bool,
}

pub struct App {
    pub target: Target,
    pub state: State,
    pub hardened: Hardened,
    pub tab: Tab,
    pub filter: Filter,
    /// The address being typed into Add.
    pub add: String,
    pub confirm: Option<Confirm>,
    pub confirm_stop: bool,
    pub form: Form,
    pub start: StartForm,
    worker: Option<Worker>,
    outbox: Vec<Call>,
    /// What was sent with no worker (tests).
    sent: Vec<Call>,
}

impl App {
    /// The window for `target`, its worker started.
    pub fn new(cc: &eframe::CreationContext<'_>, target: Target, hardened: Hardened) -> Self {
        crate::theme::install(&cc.egui_ctx);
        let ctx = cc.egui_ctx.clone();
        let worker = Worker::spawn(target.connect(), move || ctx.request_repaint());
        let mut app = Self::detached(target, hardened);
        app.worker = Some(worker);
        app
    }

    /// The window with no worker: what it sends is kept ([`App::take_sent`]) and messages
    /// are given to [`State::reduce`] by hand. For tests.
    pub fn detached(target: Target, hardened: Hardened) -> Self {
        let mut start = StartForm::default();
        if let Target::Own(app) = &target {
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
            confirm: None,
            confirm_stop: false,
            form: Form::default(),
            start,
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

    /// One frame: take the worker's news, draw, send what the frame asked for.
    pub fn draw(&mut self, ui: &mut egui::Ui) {
        if let Some(w) = &self.worker {
            for msg in w.drain() {
                self.state.reduce(msg);
            }
        }
        egui::Panel::top("title").show(ui, |ui| self.title_bar(ui));
        egui::Panel::bottom("foot").show(ui, |ui| self.foot(ui));
        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| match self.tab {
                    Tab::Overview => screens::overview(self, ui),
                    Tab::Library => screens::library(self, ui),
                    Tab::Options => screens::options(self, ui),
                    Tab::Wallet => screens::wallet(self, ui),
                });
        });
        screens::dialogs(self, ui.ctx());
        for call in std::mem::take(&mut self.outbox) {
            self.state.begin(&call);
            match &self.worker {
                Some(w) => w.send(call),
                None => self.sent.push(call),
            }
        }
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
            ui.separator();
            for (tab, name) in [
                (Tab::Overview, "Overview"),
                (Tab::Library, "Library"),
                (Tab::Options, "Options"),
                (Tab::Wallet, "Wallet"),
            ] {
                ui.selectable_value(&mut self.tab, tab, name);
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("×").on_hover_text("Close the window").clicked() {
                    ui.ctx().send_viewport_cmd(ViewportCommand::Close);
                }
                if ui.button("–").on_hover_text("Minimize").clicked() {
                    ui.ctx().send_viewport_cmd(ViewportCommand::Minimized(true));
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
        ui.horizontal(|ui| {
            match self.state.notices.back() {
                Some(n) if n.bad => {
                    ui.label(RichText::new(&n.text).color(ui.visuals().error_fg_color));
                }
                Some(n) => {
                    ui.label(&n.text);
                }
                None => {
                    ui.label(RichText::new("Ready").weak());
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                resize_grip(ui);
            });
        });
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.draw(ui);
    }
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
