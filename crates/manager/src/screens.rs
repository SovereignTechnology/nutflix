//! The Overview, Library, Options and Wallet tabs, and the confirmations of removing a video
//! and stopping the node ([`crate::publish`] has its own). Every string drawn here was cleaned
//! when it arrived ([`crate::state`]); nothing typed into a field is ever echoed back in a
//! notice.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Duration;

use eframe::egui::{self, Grid, Id, Modal, ProgressBar, RichText, TextEdit, ViewportCommand};

use crate::app::{App, Confirm, Filter, Form, Target};
use crate::node::{self, Setup};
use crate::proto::{
    self, Call, Remove, Settings, SettingsPatch, SettingsSet, VideoRef, cap, holds_nsec_text,
    setting,
};
use crate::state::{Conn, Row, plain};
use crate::{lookup, socket, text};

const GIB: f64 = (1u64 << 30) as f64;

/// What NFX-18 §6 has a client say before it first announces, and beside its switch.
pub const SEEDING_NOTICE: &str = "This node seeds what you watch and download. While it does, its IP \
address and the list of videos it seeds are public. Turn seeding off in Options.";

pub fn overview(app: &mut App, ui: &mut egui::Ui) {
    ui.heading("Node");
    // With a limit its text is wrapped: what the sandbox does not hold ends the longest line.
    let width = ui.available_width();
    Grid::new("overview")
        .num_columns(2)
        .max_col_width(width)
        .spacing([24.0, 6.0])
        .show(ui, |ui| {
            ui.label("Node");
            ui.label(app.target.label());
            ui.end_row();
            ui.label("Connection");
            match app.state.conn() {
                Conn::Up => ui.label("connected"),
                Conn::Connecting => ui.label("connecting…"),
                Conn::Down(why) => ui.label(format!("not connected: {why}")),
            };
            ui.end_row();
            if let Some(h) = &app.state.hello {
                ui.label("Version");
                ui.label(format!("nutflixd {}", h.version));
                ui.end_row();
                if let Some(id) = &h.node {
                    ui.label("Node id");
                    ui.monospace(text::short(id, 16));
                    ui.end_row();
                }
            }
            if let Some(s) = app.state.status {
                ui.label("Relays");
                ui.label(format!("{} of {} connected", s.relays_connected, s.relays));
                ui.end_row();
                ui.label("Seeding");
                ui.label(if s.seeding_on {
                    "on"
                } else if app.target.may_name_videos() {
                    "off, but for videos named with --seed or --fetch"
                } else {
                    "off"
                });
                ui.end_row();
                ui.label("Storage");
                ui.label(format!(
                    "{} of {} used",
                    text::bytes(s.held_bytes),
                    text::bytes(s.cap_bytes)
                ));
                ui.end_row();
                ui.label("Videos");
                ui.label(format!(
                    "{} seeding · {} downloading · {} paused · {} failed",
                    s.seeding, s.downloading, s.paused, s.failed
                ));
                ui.end_row();
            }
            ui.label("This window");
            ui.label(app.hardened.describe());
            ui.end_row();
        });
    ui.add_space(12.0);

    if let Target::Own(_) = app.target {
        match app.state.conn() {
            Conn::Up => {
                ui.label("Your node keeps seeding after you close this window. Opening the window again attaches to it.");
            }
            Conn::Connecting => {}
            // From inside its sandbox this window starts nothing.
            Conn::Down(_) => {
                ui.label("To start your node, close this window and open it again.");
            }
        }
    }
    if app.state.waiting("shutdown", "") {
        ui.add_space(8.0);
        ui.label("Stopping the node. Keep this window open until it has: what was asked for before that, such as a video being added, comes first.");
    } else if app.state.offers(cap::SHUTDOWN) && !app.state.stopped {
        ui.add_space(8.0);
        if ui.button("Stop node…").clicked() {
            app.confirm_stop = true;
        }
    }
}

/// All that a window outside its sandbox shows: the offer to start the own node, kept in `dir`.
/// Once that node is up, whoever started it, the program starts itself again to show it.
pub fn offer(app: &mut App, ui: &mut egui::Ui, dir: &Path) {
    // Nothing tells this window when a node comes up, or is gone again.
    ui.ctx().request_repaint_after(Duration::from_millis(500));
    if socket::listens(&node::socket(dir)) {
        let Some(again) = &app.again else {
            ui.label("Your node is up. Close this window and open another to see it: this one cannot open again by itself on this display.");
            return;
        };
        // Once: the window is drawn again each time it is asked.
        if !again.swap(true, Ordering::Relaxed) {
            ui.ctx().send_viewport_cmd(ViewportCommand::Close);
        }
        ui.label("Your node is up: the window opens again to show it.");
        return;
    }
    start_form(app, ui, dir);
    ui.add_space(12.0);
    ui.label(RichText::new(format!("This window: {}", app.hardened.describe())).weak());
}

fn start_form(app: &mut App, ui: &mut egui::Ui, dir: &Path) {
    if let Some(launched) = &app.start.launched {
        let Some(how) = launched.ended() else {
            ui.label(if app.again.is_some() {
                "Starting your node… The window opens again once it is up."
            } else {
                "Starting your node…"
            });
            ui.label(RichText::new(format!("Its log: {}", node::log(dir).display())).weak());
            return;
        };
        // It ended before it was up: say how, and offer the form again.
        app.start.error = Some(format!(
            "Your node stopped before it was up ({how}). Its log: {}",
            node::log(dir).display()
        ));
        app.start.launched = None;
    }
    ui.heading("Start your own node");
    ui.label(SEEDING_NOTICE);
    ui.add_space(6.0);
    Grid::new("start").num_columns(2).show(ui, |ui| {
        let l = ui.label("Keep videos in");
        ui.add(TextEdit::singleline(&mut app.start.store).desired_width(420.0))
            .labelled_by(l.id);
        ui.end_row();
        let l = ui.label("Relays (wss://, one a line)");
        ui.add(
            TextEdit::multiline(&mut app.start.relays)
                .desired_rows(3)
                .desired_width(420.0),
        )
        .labelled_by(l.id);
        ui.end_row();
    });
    if ui.button("Start my node").clicked() {
        app.start.error = None;
        let relays: Vec<String> = app
            .start
            .relays
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_owned)
            .collect();
        let (in_relays, in_store) = (
            holds_nsec_text(&app.start.relays),
            holds_nsec_text(&app.start.store),
        );
        if in_relays || in_store {
            // Out of every field it was typed into, so it is never drawn again.
            if in_relays {
                app.start.relays.clear();
            }
            if in_store {
                app.start.store.clear();
            }
            app.start.error = Some(
                "That was a secret key (nsec): it was not kept. Give a folder and relay addresses."
                    .into(),
            );
            return;
        }
        let setup = Setup {
            store: PathBuf::from(app.start.store.trim()),
            relays,
        };
        let ctx = ui.ctx().clone();
        // Checked whole before it is saved: one the node would refuse never replaces the
        // setup kept from an earlier start.
        let started = node::check_setup(&setup)
            .and_then(|()| node::save(dir, &setup))
            .and_then(|()| node::start(dir, &setup, move || ctx.request_repaint()));
        match started {
            Ok(launched) => app.start.launched = Some(launched),
            Err(e) => app.start.error = Some(text::line(&e, 300)),
        }
    }
    if let Some(e) = &app.start.error {
        ui.label(RichText::new(e).color(ui.visuals().error_fg_color));
    }
}

/// What a node that is up is said to lack: `without` when it was started without a key, which
/// is all such a node says of it, else `other`.
pub fn lacks(app: &App, without: &str, other: &str) -> RichText {
    let keyless = app.state.hello.as_ref().is_some_and(|h| h.node.is_none());
    RichText::new(if keyless {
        format!("This node was started without a key (--key), so it {without}.")
    } else {
        other.to_owned()
    })
    .weak()
}

/// The library's columns, and what is said of the ones that need it.
const COLUMNS: [(&str, &str); 8] = [
    ("Title", ""),
    ("Size", ""),
    ("Held", ""),
    ("State", ""),
    (
        "Received",
        "What the node fetched from others since it started.",
    ),
    (
        "Sent",
        "What the node sent to other nodes since it started. What browsers fetched from it is \
         not counted.",
    ),
    ("Seeders", "Others that seed it, as far as the node knows."),
    ("", ""),
];

pub fn library(app: &mut App, ui: &mut egui::Ui) {
    let can = app.state.offers(cap::LIBRARY);
    if app.state.up() && !can {
        ui.label(lacks(
            app,
            "keeps no library",
            "This node shows no library here.",
        ));
        return;
    }
    lookup::add_row(app, ui);
    if let (Some(held), Some(cap_bytes)) = (app.state.held_bytes, app.state.cap_bytes) {
        ui.label(
            RichText::new(format!(
                "{} of {} used",
                text::bytes(held),
                text::bytes(cap_bytes)
            ))
            .weak(),
        );
    }
    ui.separator();
    // What a lookup found is shown in place of the library until it is closed.
    if let Some(found) = app.state.creator.take() {
        if lookup::results(app, ui, &found) {
            app.state.creator = Some(found);
        }
        return;
    }
    ui.horizontal(|ui| {
        for (f, name) in [
            (Filter::All, "All"),
            (Filter::Downloading, "Downloading"),
            (Filter::Seeding, "Seeding"),
            (Filter::Paused, "Paused"),
        ] {
            ui.selectable_value(&mut app.filter, f, name);
        }
    });

    let rows: Vec<Row> = app
        .state
        .rows
        .iter()
        .filter(|r| match app.filter {
            Filter::All => true,
            Filter::Downloading => r.downloading(),
            Filter::Seeding => r.seeding(),
            Filter::Paused => r.paused,
        })
        .cloned()
        .collect();
    if rows.is_empty() {
        ui.label(
            RichText::new(if app.state.rows.is_empty() {
                "Nothing here yet."
            } else {
                "Nothing in this view."
            })
            .weak(),
        );
        return;
    }
    let seeding_off = app.state.seeding_off();
    // The titles get all the width the other columns leave (810 points), and some in a small
    // window too, where the table is then moved sideways to reach its end.
    let titles = (ui.available_width() - 810.0).max(160.0);
    let table = Grid::new("library")
        .num_columns(8)
        .striped(true)
        .spacing([16.0, 6.0]);
    egui::ScrollArea::horizontal()
        .id_salt("library")
        .show(ui, |ui| {
            table.show(ui, |ui| {
                for (h, about) in COLUMNS {
                    let label = ui.label(RichText::new(h).strong());
                    if !about.is_empty() {
                        label.on_hover_text(about);
                    }
                }
                ui.end_row();
                for r in &rows {
                    ui.vertical(|ui| {
                        ui.set_width(titles);
                        ui.label(&r.title);
                        ui.label(RichText::new(r.id()).small().weak());
                    })
                    .response
                    .on_hover_text(text::line(&r.a, text::ADDRESS));
                    ui.label(if r.size > 0 {
                        text::bytes(r.size)
                    } else {
                        "–".into()
                    });
                    match r.progress() {
                        Some(p) => ui.add(
                            ProgressBar::new(p)
                                .desired_width(110.0)
                                .text(format!("{:.0}%", p * 100.0)),
                        ),
                        None => ui.label("–"),
                    };
                    let state = ui.label(state_text(r));
                    if let Some(d) = &r.detail {
                        state.on_hover_text(d);
                    }
                    ui.label(text::bytes(r.received));
                    ui.label(r.sent.map_or_else(|| "–".into(), text::bytes));
                    ui.label(r.seeders.to_string());
                    ui.horizontal(|ui| {
                        let busy = app.state.busy(&r.a);
                        let ok = can && !busy;
                        if r.paused {
                            let resume = ui
                                .add_enabled(ok && !seeding_off, egui::Button::new("Resume"))
                                .on_disabled_hover_text(if seeding_off {
                                    "Seeding is off: turn it on in Options first."
                                } else {
                                    "Not now: the node is at this video."
                                });
                            if resume.clicked() {
                                app.send(Call::Resume(VideoRef { a: r.a.clone() }));
                            }
                        } else if ui.add_enabled(ok, egui::Button::new("Pause")).clicked() {
                            app.send(Call::Pause(VideoRef { a: r.a.clone() }));
                        }
                        if ui.add_enabled(ok, egui::Button::new("Remove…")).clicked() {
                            app.confirm = Some(Confirm {
                                a: r.a.clone(),
                                title: r.title.clone(),
                                published: r.published,
                                held: r.held,
                                delete_files: false,
                            });
                        }
                        if ui.small_button("Copy address").clicked() {
                            match copyable(&r.a) {
                                Some(a) => ui.ctx().copy_text(a),
                                None => app.state.notice(
                                    "This address has characters an address never has: not copied",
                                    true,
                                ),
                            }
                        }
                    });
                    ui.end_row();
                }
            });
        });
    if app.state.truncated {
        ui.label(
            RichText::new(format!(
                "The node listed its first {} videos only.",
                proto::MAX_LISTED
            ))
            .weak(),
        );
    }
}

/// A video's state, in words.
pub fn state_text(r: &Row) -> &'static str {
    if r.paused {
        return "Paused";
    }
    match r.state {
        proto::State::Resolving => "Finding it",
        proto::State::Fetching => "Downloading",
        proto::State::Seeding => "Seeding",
        proto::State::Unannounced => "Seeding (not announced)",
        proto::State::AwaitingRelay => "Waiting for a relay",
        proto::State::Serving => "Serving",
        proto::State::Deleted => "Withdrawn by its creator",
        proto::State::Failed => "Failed",
        proto::State::Unknown => "Unknown",
    }
}

pub fn options(app: &mut App, ui: &mut egui::Ui) {
    if !app.state.offers(cap::SETTINGS) {
        ui.label(RichText::new("This node does not take options from the window.").weak());
        return;
    }
    let refused = app.state.settings_refused.as_ref().map(|why| {
        RichText::new(format!(
            "The node did not give its options ({why}); asking again."
        ))
        .color(ui.visuals().error_fg_color)
    });
    let Some(now) = app.state.settings.as_ref().map(|s| s.settings.clone()) else {
        ui.label(refused.unwrap_or_else(|| RichText::new("Reading the node's options…").weak()));
        return;
    };
    // From a save until the node says what it has after it, the form stays as it is: an
    // edit made meanwhile would be measured against settings the node no longer has.
    let saving = app.state.saving();
    // Filled from what the node says, and put on top of it again whenever that changes (a
    // reconnect, a save read back, a change made elsewhere): edits are kept, and every other
    // field shows what the node has now.
    if app.form.from.as_ref() != Some(&now) {
        app.form = rebase(&app.form, &now);
    }
    let pinned = |name: &str| app.state.pinned(name);
    let (p_relays, p_iroh, p_cap, p_seed) = (
        pinned(setting::RELAYS),
        pinned(setting::IROH_RELAYS),
        pinned(setting::CAP_BYTES),
        pinned(setting::SEEDING),
    );
    let fixed = RichText::new("fixed on the node's command line").weak();
    Grid::new("options")
        .num_columns(3)
        .spacing([16.0, 8.0])
        .show(ui, |ui| {
            let l = ui.label("Relays (wss://, one a line)");
            ui.add_enabled(
                !p_relays && !saving,
                TextEdit::multiline(&mut app.form.relays)
                    .desired_rows(3)
                    .desired_width(380.0),
            )
            .labelled_by(l.id);
            if p_relays {
                ui.label(fixed.clone());
            } else {
                ui.label("");
            }
            ui.end_row();
            let l = ui.label("iroh relays (one a line)");
            ui.add_enabled(
                !p_iroh && !saving,
                TextEdit::multiline(&mut app.form.iroh_relays)
                    .desired_rows(2)
                    .desired_width(380.0),
            )
            .labelled_by(l.id);
            if p_iroh {
                ui.label(fixed.clone());
            } else {
                ui.label("");
            }
            ui.end_row();
            let l = ui.label("Storage cap (GiB)");
            ui.add_enabled(
                !p_cap && !saving,
                TextEdit::singleline(&mut app.form.cap_gib).desired_width(120.0),
            )
            .labelled_by(l.id);
            if p_cap {
                ui.label(fixed.clone());
            } else {
                ui.label("");
            }
            ui.end_row();
            ui.label("Seeding");
            ui.add_enabled(
                !p_seed && !saving,
                egui::Checkbox::new(&mut app.form.seeding, "Seed what this node holds"),
            );
            if p_seed {
                ui.label(fixed.clone());
            } else {
                ui.label("");
            }
            ui.end_row();
        });
    ui.label(RichText::new(SEEDING_NOTICE).weak());
    if app.target.may_name_videos() {
        let said = "Videos named on the node's command line are seeded (--seed, --fetch) or served (--pull) either way.";
        ui.label(RichText::new(said).weak());
    }
    ui.add_space(8.0);
    if saving {
        ui.label(refused.unwrap_or_else(|| {
            RichText::new("Saving… The form opens again once the node has said what it now has.")
                .weak()
        }));
    }
    let can = edited(&app.form) && !saving;
    ui.horizontal(|ui| {
        if ui
            .add_enabled(can, egui::Button::new("Save and restart node"))
            .clicked()
        {
            match patch(&app.form) {
                Ok(p) if p.is_empty() => app.state.notice("Nothing changed", false),
                Ok(p) => app.send(Call::SettingsSet(SettingsSet { settings: p })),
                Err(why) => {
                    drop_secrets(&mut app.form, &now);
                    app.state.notice(format!("Not saved: {why}"), true);
                }
            }
        }
        if ui
            .add_enabled(can, egui::Button::new("Undo changes"))
            .clicked()
        {
            app.form = fill(&now);
        }
    });
}

/// The form put on top of `now`, what the node has now: each field edited since the form
/// was filled keeps its edit, and every other field shows `now`'s value. So the form never
/// shows a value the node does not have unless it was typed, and a save, which sends only
/// what differs from `now`, leaves the node with what the form shows.
fn rebase(f: &Form, now: &Settings) -> Form {
    let Some(from) = &f.from else {
        return fill(now);
    };
    let fresh = fill(now);
    Form {
        relays: if lines(&f.relays) != from.relays {
            f.relays.clone()
        } else {
            fresh.relays
        },
        iroh_relays: if lines(&f.iroh_relays) != from.iroh_relays {
            f.iroh_relays.clone()
        } else {
            fresh.iroh_relays
        },
        cap_gib: if f.cap_gib.trim() != fill(from).cap_gib {
            f.cap_gib.clone()
        } else {
            fresh.cap_gib
        },
        seeding: if f.seeding != from.seeding {
            f.seeding
        } else {
            now.seeding
        },
        from: Some(now.clone()),
    }
}

fn fill(s: &Settings) -> Form {
    Form {
        relays: s.relays.join("\n"),
        iroh_relays: s.iroh_relays.join("\n"),
        cap_gib: format!("{:.1}", s.cap_bytes as f64 / GIB),
        seeding: s.seeding,
        from: Some(s.clone()),
    }
}

/// Put each field a secret key was typed into back to what the node has.
fn drop_secrets(f: &mut Form, now: &Settings) {
    let has = fill(now);
    for (field, has) in [
        (&mut f.relays, has.relays),
        (&mut f.iroh_relays, has.iroh_relays),
        (&mut f.cap_gib, has.cap_gib),
    ] {
        if holds_nsec_text(field) {
            *field = has;
        }
    }
}

fn lines(s: &str) -> Vec<String> {
    s.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The form differs from what it was filled from.
pub fn edited(f: &Form) -> bool {
    f.from.as_ref().is_some_and(|from| differs(f, from))
}

/// The form shows something other than `s`.
fn differs(f: &Form, s: &Settings) -> bool {
    lines(&f.relays) != s.relays
        || lines(&f.iroh_relays) != s.iroh_relays
        || f.cap_gib.trim() != fill(s).cap_gib
        || f.seeding != s.seeding
}

/// An address whole, as the node sent it, if it is one plain line ([`plain`]).
pub fn copyable(a: &str) -> Option<String> {
    plain(a).then(|| a.to_owned())
}

/// Only what changed, checked as the node will check it. A secret key typed into a field
/// is refused and never echoed.
pub fn patch(f: &Form) -> Result<SettingsPatch, String> {
    let Some(from) = &f.from else {
        return Ok(SettingsPatch::default());
    };
    if [&f.relays, &f.iroh_relays, &f.cap_gib]
        .into_iter()
        .any(|field| holds_nsec_text(field))
    {
        return Err("that was a secret key (nsec): it was neither sent nor kept".into());
    }
    let mut p = SettingsPatch::default();
    let relays = lines(&f.relays);
    if relays != from.relays {
        node::check_relays(&relays)?;
        p.relays = Some(relays);
    }
    let iroh = lines(&f.iroh_relays);
    if iroh != from.iroh_relays {
        if iroh.len() > proto::limit::IROH_RELAYS
            || iroh
                .iter()
                .any(|u| !u.starts_with("https://") || u.len() > proto::limit::URL)
        {
            return Err(format!(
                "iroh relays are https:// addresses, at most {}",
                proto::limit::IROH_RELAYS
            ));
        }
        p.iroh_relays = Some(iroh);
    }
    if f.cap_gib.trim() != fill(from).cap_gib {
        let gib: f64 = f
            .cap_gib
            .trim()
            .parse()
            .map_err(|_| "the storage cap is a number of GiB".to_owned())?;
        let bytes = gib * GIB;
        let (lo, hi) = (proto::limit::CAP_MIN as f64, proto::limit::CAP_MAX as f64);
        if !(lo..=hi).contains(&bytes) {
            return Err(format!(
                "the storage cap is {} to {}",
                text::bytes(proto::limit::CAP_MIN),
                text::bytes(proto::limit::CAP_MAX)
            ));
        }
        p.cap_bytes = Some(bytes as u64);
    }
    if f.seeding != from.seeding {
        p.seeding = Some(f.seeding);
    }
    Ok(p)
}

pub fn wallet(app: &mut App, ui: &mut egui::Ui) {
    if app.state.offers(cap::WALLET) {
        ui.label("This node offers a wallet, and this build of the window cannot show it yet.");
    } else {
        ui.label("Payments are not in this build. When the node offers them, its balance and cash-out appear here.");
    }
}

/// The confirmations: removing a video, and stopping the node.
pub fn dialogs(app: &mut App, ctx: &egui::Context) {
    if let Some(mut c) = app.confirm.take() {
        let mut keep = true;
        let shown = Modal::new(Id::unique("remove")).show(ctx, |ui| {
            ui.heading("Remove this video?");
            ui.label(&c.title);
            ui.add_space(6.0);
            if c.published {
                ui.label("It was published from this node: its files stay.");
            } else {
                ui.checkbox(
                    &mut c.delete_files,
                    format!("Also delete its files ({})", text::bytes(c.held)),
                );
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ui.button("Remove").clicked() {
                    app.send(Call::Remove(Remove {
                        a: c.a.clone(),
                        delete_files: c.delete_files && !c.published,
                    }));
                    keep = false;
                }
                if ui.button("Cancel").clicked() {
                    keep = false;
                }
            });
        });
        if keep && !shown.should_close() {
            app.confirm = Some(c);
        }
    }
    if app.confirm_stop {
        let shown = Modal::new(Id::unique("stop")).show(ctx, |ui| {
            ui.heading("Stop the node?");
            ui.label("It stops seeding and downloading until it is started again.");
            if let Some(p) = &app.state.publishing {
                ui.label(format!(
                    "It is publishing “{}”. Stopping the node cuts that off, but if it is nearly done the video may still go out.",
                    text::title(&p.title)
                ));
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ui.button("Stop node").clicked() {
                    app.send(Call::Shutdown);
                    app.confirm_stop = false;
                }
                if ui.button("Cancel").clicked() {
                    app.confirm_stop = false;
                }
            });
        });
        if shown.should_close() {
            app.confirm_stop = false;
        }
    }
}
