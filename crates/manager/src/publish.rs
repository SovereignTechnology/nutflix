//! The Publish tab: a package on the node's machine, published under a creator key the node
//! keeps. The window never has a key, only its npub; what is typed is never echoed in an
//! error, and a secret key typed into a field is neither sent nor kept.

use eframe::egui::{self, Button, ComboBox, Grid, Id, Modal, RichText, TextEdit};
use rustix::rand::{GetRandomFlags, getrandom};

use crate::app::App;
use crate::proto::{self, Call, Publish, cap, limit};
use crate::screens::{copyable, lacks};
use crate::state::{Published, State, short_a, short_npub};
use crate::{npub, text};

/// The form, as typed.
#[derive(Debug, Clone, Default)]
pub struct Form {
    /// The package's folder on the node's machine.
    pub package: String,
    /// The creator key picked, by npub.
    pub key: Option<String>,
    pub title: String,
    pub description: String,
    /// With commas between them.
    pub tags: String,
    /// What is wrong with it.
    pub error: Option<String>,
    /// What the form says, found right and not sent yet: asked about first.
    pub confirm: Option<Publish>,
    /// Making a key is being asked about.
    pub confirm_key: bool,
    /// The key that was picked when another was asked for.
    before: Option<String>,
    /// Sent, and the form not yet told how it went.
    sent: bool,
}

impl Form {
    /// Take what `state` has for the form: a key just made is the one picked, unless another
    /// was picked meanwhile, and a video that went out leaves the form. One that did not stays,
    /// to be put right and sent again.
    pub fn take_up(&mut self, state: &mut State) {
        if let Some(npub) = state.made_key.take()
            && self.key == self.before
        {
            self.key = Some(npub);
        }
        if self.sent && state.publishing.is_none() {
            self.sent = false;
            if matches!(state.published, Some(Published::Out { .. })) {
                *self = Self {
                    key: self.key.take(),
                    ..Self::default()
                };
            }
        }
    }

    /// The fields' text.
    pub fn fields(&self) -> [&str; 4] {
        [&self.package, &self.title, &self.description, &self.tags]
    }

    /// Whether a secret key is in a field.
    pub fn holds_secret(&self) -> bool {
        self.fields().into_iter().any(holds_nsec)
    }

    /// Empty each field a secret key was typed into. True when there was one.
    fn drop_secrets(&mut self) -> bool {
        let found = self.holds_secret();
        for field in [
            &mut self.package,
            &mut self.title,
            &mut self.description,
            &mut self.tags,
        ] {
            if holds_nsec(field) {
                field.clear();
            }
        }
        found
    }

    /// What to send, checked as the node will check it: with one of `keys`, the creator keys
    /// it holds. An error says what is wrong and nothing of what was typed.
    fn request(&self, keys: &[String]) -> Result<Publish, String> {
        let over = |what: &str, max: usize| format!("{what} is over {max} characters");
        // A mention, no key (that went before this): the text stays, to be put another way.
        for (what, field) in ["folder's path", "title", "description", "tags"]
            .into_iter()
            .zip(self.fields())
        {
            if proto::holds_nsec_text(field) {
                return Err(format!(
                    "a secret key begins with “nsec1”, and the {what} has that in it. The node takes no text that does, key or not: write it another way"
                ));
            }
        }
        let package = self.package.trim();
        if !package.starts_with('/') {
            return Err("give the package's folder by its whole path, which starts with /".into());
        }
        if package.len() > limit::PATH {
            return Err("the path of the package's folder is too long".into());
        }
        let Some(key) = self.key.as_ref().filter(|k| keys.contains(k)) else {
            return Err("pick a creator key, or make one".into());
        };
        let title: String = self.title.trim().chars().filter(printed).collect();
        if title.is_empty() {
            return Err("give the video a title".into());
        }
        if title.chars().count() > limit::TITLE {
            return Err(over("the title", limit::TITLE));
        }
        let description: String = self
            .description
            .trim()
            .chars()
            .filter(|c| matches!(c, '\n' | '\t') || printed(c))
            .collect();
        if description.chars().count() > limit::DESCRIPTION {
            return Err(over("the description", limit::DESCRIPTION));
        }
        let mut tags: Vec<String> = Vec::new();
        for tag in self.tags.split(',') {
            let tag: String = tag.chars().filter(printed).collect();
            // As NIP-24 has them: without the # and in lowercase.
            let tag = tag.trim().trim_start_matches('#').trim().to_lowercase();
            if tag.chars().count() > limit::TAG {
                return Err(over("a tag", limit::TAG));
            }
            if !tag.is_empty() && !tags.contains(&tag) {
                if tags.len() == limit::TAGS {
                    return Err(format!("there are more than {} tags", limit::TAGS));
                }
                tags.push(tag);
            }
        }
        let publish = Publish {
            attempt: attempt()?,
            package: package.to_owned(),
            key: key.clone(),
            title,
            description: (!description.is_empty()).then_some(description),
            alt: None,
            tags,
        };
        // The protocol's own check, should it hold the form to more than the above.
        match Call::Publish(publish.clone()).check() {
            Ok(()) => Ok(publish),
            Err(_) => Err("the node would not take a value in the form".into()),
        }
    }
}

/// Whether `s` holds a secret key, or most of one: `nsec1`, in any case, and what a key goes on
/// with. A text that only mentions `nsec1` does not.
fn holds_nsec(s: &str) -> bool {
    /// Of the 58 characters a key has after its prefix.
    const MOST: usize = 20;
    let s = s.as_bytes();
    s.windows(5).enumerate().any(|(at, w)| {
        w.eq_ignore_ascii_case(b"nsec1")
            && s[at + 5..]
                .iter()
                .take_while(|b| npub::ALPHABET.contains(&b.to_ascii_lowercase()))
                .count()
                >= MOST
    })
}

/// Whether the text to be published holds what may be a secret key in hex. It may as well be
/// a file's sha256, so it is pointed out and not refused.
fn holds_hex_key(p: &Publish) -> bool {
    [&p.title]
        .into_iter()
        .chain(&p.description)
        .chain(&p.tags)
        .any(|text| proto::holds_key(text))
}

fn printed(c: &char) -> bool {
    !c.is_control()
}

/// 16 bytes drawn at random, in hex: the name the outcome of one publish is read by.
fn attempt() -> Result<String, String> {
    let mut bytes = [0u8; proto::ATTEMPT_HEX / 2];
    let mut drawn = 0;
    while drawn < bytes.len() {
        match getrandom(&mut bytes[drawn..], GetRandomFlags::empty()) {
            Ok(n) => drawn += n,
            Err(rustix::io::Errno::INTR) => {}
            Err(e) => return Err(format!("no random number could be drawn: {e}")),
        }
    }
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

pub fn screen(app: &mut App, ui: &mut egui::Ui) {
    if !app.state.offers(cap::PUBLISH) {
        outcome(app, ui);
        ui.label(if app.state.up() {
            let other = "This node does not publish from the window.";
            lacks(app, "publishes nothing", other)
        } else {
            RichText::new("Not connected to a node.").weak()
        });
        return;
    }
    if app.state.keys.is_none()
        && app.state.keys_refused.is_none()
        && !app.state.waiting("keys", "")
    {
        app.send(Call::Keys);
    }
    let seeding_off = app.state.seeding_off();
    let free = app.state.publishing.is_none();
    ui.add_enabled_ui(free, |ui| {
        form(app, ui);
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if ui
                .add_enabled(!seeding_off, Button::new("Publish…"))
                .clicked()
            {
                submit(app);
            }
            if seeding_off {
                let said = "Seeding is off: turn it on in Options to publish.";
                ui.label(RichText::new(said).weak());
            }
        });
    });
    if let Some(e) = &app.publish.error {
        ui.label(RichText::new(format!("Not sent: {e}")).color(ui.visuals().error_fg_color));
    }
    outcome(app, ui);
}

fn form(app: &mut App, ui: &mut egui::Ui) {
    const WIDTH: f32 = 440.0;
    Grid::new("publish")
        .num_columns(2)
        .spacing([16.0, 8.0])
        .show(ui, |ui| {
            let l = ui.label("Package folder");
            ui.vertical(|ui| {
                ui.add(
                    TextEdit::singleline(&mut app.publish.package)
                        .hint_text("/home/me/videos/bunny.pkg")
                        .desired_width(WIDTH),
                )
                .labelled_by(l.id);
                let said = "On the node's machine, made there by nutflix-package.";
                ui.label(RichText::new(said).small().weak());
            });
            ui.end_row();
            let l = ui.label("Creator key");
            ui.horizontal(|ui| key_row(app, ui, l.id));
            ui.end_row();
            let l = ui.label("Title");
            ui.add(TextEdit::singleline(&mut app.publish.title).desired_width(WIDTH))
                .labelled_by(l.id);
            ui.end_row();
            let l = ui.label("Description");
            // A long one scrolls in its field, and what is below it stays in sight.
            egui::ScrollArea::vertical()
                .id_salt("description")
                .max_height(160.0)
                .show(ui, |ui| {
                    let field = TextEdit::multiline(&mut app.publish.description)
                        .desired_rows(3)
                        .desired_width(WIDTH);
                    ui.add(field).labelled_by(l.id);
                });
            ui.end_row();
            let l = ui.label("Tags");
            ui.add(
                TextEdit::singleline(&mut app.publish.tags)
                    .hint_text("travel, boats")
                    .desired_width(WIDTH),
            )
            .labelled_by(l.id);
            ui.end_row();
        });
}

/// The creator keys to pick from, and making another.
fn key_row(app: &mut App, ui: &mut egui::Ui, label: Id) {
    if let Some(keys) = &app.state.keys {
        // One the node does not hold is not picked, and the only one needs no picking.
        if app.publish.key.as_ref().is_none_or(|k| !keys.contains(k)) {
            app.publish.key = (keys.len() == 1).then(|| keys[0].clone());
        }
        if keys.is_empty() {
            ui.label(RichText::new("The node has none yet.").weak());
        } else {
            let picked = match &app.publish.key {
                Some(npub) => RichText::new(short_npub(npub)).monospace(),
                None => RichText::new("pick one"),
            };
            ComboBox::from_id_salt("creator-key")
                .width(220.0)
                .selected_text(picked)
                .show_ui(ui, |ui| {
                    for npub in keys {
                        let shown = RichText::new(short_npub(npub)).monospace();
                        ui.selectable_value(&mut app.publish.key, Some(npub.clone()), shown);
                    }
                })
                .response
                .labelled_by(label);
        }
    } else if let Some(why) = &app.state.keys_refused {
        let said = format!("The node did not give its creator keys: {why}.");
        ui.label(RichText::new(said).color(ui.visuals().error_fg_color));
        if ui.button("Ask again").clicked() {
            app.send(Call::Keys);
        }
    } else {
        ui.label(RichText::new("Reading the node's creator keys…").weak());
    }
    if let Some(npub) = &app.publish.key
        && ui
            .small_button("Copy npub")
            .on_hover_text(text::line(npub, limit::NPUB))
            .clicked()
    {
        ui.ctx().copy_text(npub.clone());
    }
    let room = app
        .state
        .keys
        .as_ref()
        .is_some_and(|k| k.len() < proto::MAX_KEYS);
    let free = room && !app.state.waiting("key.create", "");
    if ui.add_enabled(free, Button::new("New key…")).clicked() {
        app.publish.confirm_key = true;
    }
}

/// The form's button: what is wrong with the form is said, or the last question asked.
fn submit(app: &mut App) {
    app.publish.error = None;
    if app.publish.drop_secrets() {
        app.publish.error = Some(
            "that was a secret key (nsec), and it was not kept. The node makes and keeps creator keys itself: pick one by its npub"
                .into(),
        );
        return;
    }
    match app
        .publish
        .request(app.state.keys.as_deref().unwrap_or_default())
    {
        Ok(publish) => app.publish.confirm = Some(publish),
        Err(why) => app.publish.error = Some(why),
    }
}

/// What to say of the publish `state` is at, which stands differently before the node has it,
/// while it is at it, and while there is no node to ask.
fn under_way(state: &State) -> &'static str {
    if state.at_publish {
        "The node copies and checks the whole package first, which can take minutes. You can close this window meanwhile: the node goes on. Keep it open to learn how this publish went. Later only the node's log tells, and it may not say which publish a line is about. The library does not: it may list an older version of the video, or miss one that is out."
    } else if state.up() {
        "Keep this window open until the node has it: what was asked for before it, such as a video being added, comes first."
    } else if state.stopped {
        "The node was told to stop: it finishes a publish that takes 10 seconds at most and cuts a longer one off. This window asks how it went once a node answers here again."
    } else {
        "This window is not connected to the node, which goes on with the publish if it is running. The window asks how it went once it is connected again. One opened after it cannot: if you close this one, only the node's log tells."
    }
}

/// How the last publish stands.
fn outcome(app: &mut App, ui: &mut egui::Ui) {
    if let Some(p) = &app.state.publishing {
        ui.label(format!("Publishing “{}”…", text::title(&p.title)));
        ui.label(RichText::new(under_way(&app.state)).weak());
        return;
    }
    let bad = |ui: &mut egui::Ui, said: String| {
        ui.label(RichText::new(said).color(ui.visuals().error_fg_color));
    };
    match &app.state.published {
        None => {}
        Some(Published::Out { a, relays }) => {
            let copy = copyable(a);
            ui.horizontal(|ui| {
                ui.label(format!(
                    "Published {}: {} took it.",
                    short_a(a),
                    text::count(*relays as usize, "relay")
                ));
                if let Some(a) = copy
                    && ui.small_button("Copy address").clicked()
                {
                    ui.ctx().copy_text(a);
                }
            });
        }
        Some(Published::Refused(why)) => bad(ui, format!("Publishing failed: {why}.")),
        Some(Published::Unknown) => bad(
            ui,
            "Whether it was published is not known. The node's log has the cause, if there was one."
                .into(),
        ),
        Some(Published::Elsewhere(p)) => {
            ui.label(format!(
                "Another node answers here now than the one that was to publish “{}”.",
                text::title(&p.title)
            ));
            ui.label(
                RichText::new(
                    "That one may still be at it. This window asks how it went once that one answers here again.",
                )
                .weak(),
            );
        }
    }
}

/// What goes out with `p`, to be read once more: it cannot be called back.
fn to_be_published(ui: &mut egui::Ui, p: &Publish) {
    let title = text::line(&p.title, limit::TITLE);
    ui.label(RichText::new(if title.is_empty() {
        "(no title)".to_owned()
    } else {
        title
    }));
    ui.label(RichText::new(short_npub(&p.key)).monospace());
    // The end of a path says which folder it is.
    let folder = text::ends(&text::line(&p.package, limit::PATH), 40, 160);
    ui.label(RichText::new(format!("Folder: {folder}")).weak());
    let said = match &p.description {
        Some(d) => format!(
            "Description ({}): {}",
            text::count(d.chars().count(), "character"),
            text::line(d, text::DETAIL)
        ),
        None => "No description.".into(),
    };
    ui.label(RichText::new(said).weak());
    let said = if p.tags.is_empty() {
        "No tags.".into()
    } else {
        let all = limit::TAGS * (limit::TAG + 2);
        format!("Tags: {}", text::line(&p.tags.join(", "), all))
    };
    ui.label(RichText::new(said).weak());
}

/// The confirmations: making a creator key, and publishing.
pub fn dialogs(app: &mut App, ctx: &egui::Context) {
    const WIDTH: f32 = 460.0;
    if app.publish.confirm_key {
        let mut keep = true;
        let shown = Modal::new(Id::unique("new-key")).show(ctx, |ui| {
            ui.set_max_width(WIDTH);
            ui.heading("Make a creator key?");
            ui.label("The node makes it and keeps it, in the folder creator-keys of its state directory. This window never has it, and cannot delete it.");
            ui.label("Back that folder up. Whoever has the key's file can publish as this creator, and without it nobody can change or withdraw what was published.");
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ui.button("Make key").clicked() {
                    app.publish.before = app.publish.key.clone();
                    app.send(Call::KeyCreate);
                    keep = false;
                }
                if ui.button("Cancel").clicked() {
                    keep = false;
                }
            });
        });
        app.publish.confirm_key = keep && !shown.should_close();
    }
    if let Some(p) = app.publish.confirm.take() {
        let (mut keep, mut send) = (true, false);
        let shown = Modal::new(Id::unique("publish")).show(ctx, |ui| {
            ui.set_max_width(WIDTH);
            ui.heading("Publish this video?");
            // The buttons stay in sight, however much there is to read.
            let room = (ui.ctx().content_rect().height() - 320.0).max(80.0);
            egui::ScrollArea::vertical()
                .max_height(room)
                .show(ui, |ui| to_be_published(ui, &p));
            ui.add_space(6.0);
            ui.label("Anyone can then find it under this creator key and download it from this node. While the node seeds it, the node's IP address is public.");
            ui.label("Withdrawing it takes a terminal (nutflixd delete), and copies others hold stay.");
            if holds_hex_key(&p) {
                let said = "Its text has 64 hex digits in a row. If they are a secret key, cancel and take them out: what is published cannot be called back.";
                ui.label(RichText::new(said).color(ui.visuals().error_fg_color));
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                send = ui.button("Publish").clicked();
                if ui.button("Cancel").clicked() {
                    keep = false;
                }
            });
        });
        if send {
            app.publish.sent = true;
            app.send(Call::Publish(p));
        } else if keep && !shown.should_close() {
            app.publish.confirm = Some(p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "npub1qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqq";

    fn good() -> Form {
        Form {
            package: "/srv/bunny.pkg".into(),
            key: Some(KEY.into()),
            title: "A title".into(),
            ..Form::default()
        }
    }

    fn refused(form: &Form) -> String {
        form.request(&[KEY.to_owned()]).unwrap_err()
    }

    #[test]
    fn a_form_goes_out_as_typed_but_for_what_does_not_belong_in_it() {
        let form = Form {
            package: " /srv/bunny.pkg \n".into(),
            title: "  Big\u{7} Buck Bunny ".into(),
            description: "Two\r\nlines\u{1b}[0m ".into(),
            tags: "#Animation, boats ,, # Boats,\tshort film,".into(),
            ..good()
        };
        let p = form.request(&[KEY.to_owned()]).unwrap();
        assert_eq!(p.package, "/srv/bunny.pkg");
        assert_eq!((p.key.as_str(), p.title.as_str()), (KEY, "Big Buck Bunny"));
        assert_eq!(p.description.as_deref(), Some("Two\nlines[0m"));
        assert_eq!(p.tags, ["animation", "boats", "short film"]);
        assert_eq!(p.alt, None);
        // Letters that join or change direction are the creator's own to use.
        let joined = Form {
            title: "\u{1f469}\u{200d}\u{1f680} نمی\u{200c}خواهم".into(),
            ..good()
        };
        let sent = joined.request(&[KEY.to_owned()]).unwrap();
        assert_eq!(sent.title, joined.title);
        assert_eq!(sent.description, None);
    }

    #[test]
    fn each_publish_has_an_attempt_of_its_own() {
        let form = good();
        let keys = [KEY.to_owned()];
        let (one, two) = (form.request(&keys).unwrap(), form.request(&keys).unwrap());
        assert_eq!(one.attempt.len(), proto::ATTEMPT_HEX);
        assert_ne!(one.attempt, two.attempt);
        assert!(Call::Publish(one).check().is_ok());
    }

    #[test]
    fn a_form_the_node_would_refuse_is_not_sent_and_says_what_is_wrong() {
        let says = |form: Form, what: &str| {
            let why = refused(&form);
            assert!(why.contains(what), "{why}");
        };
        for package in ["", "bunny.pkg", "~/bunny.pkg", "./bunny.pkg"] {
            let package = package.to_owned();
            says(Form { package, ..good() }, "whole path");
        }
        let package = format!("/{}", "p".repeat(limit::PATH));
        says(Form { package, ..good() }, "too long");
        says(
            Form {
                key: None,
                ..good()
            },
            "creator key",
        );
        // One the node does not hold, as after it came back with other keys.
        let why = good().request(&[]).unwrap_err();
        assert!(why.contains("creator key"), "{why}");
        for title in ["", "  \u{7} "] {
            let title = title.to_owned();
            says(Form { title, ..good() }, "a title");
        }
        let title = "t".repeat(limit::TITLE + 1);
        says(Form { title, ..good() }, "the title is over 200");
        let description = "d".repeat(limit::DESCRIPTION + 1);
        let long = Form {
            description,
            ..good()
        };
        says(long, "the description is over 10000");
        let tags = "t".repeat(limit::TAG + 1);
        says(Form { tags, ..good() }, "a tag is over 64");
        let many: Vec<String> = (0..=limit::TAGS).map(|n| format!("tag{n}")).collect();
        let tags = many.join(",");
        says(Form { tags, ..good() }, "more than 16 tags");
        // As many as there may be, each as long as it may be.
        let most = Form {
            title: "é".repeat(limit::TITLE),
            description: "\u{1f469}".repeat(limit::DESCRIPTION),
            // Each named twice is still one.
            tags: [&many[1..], &many[1..]].concat().join(","),
            ..good()
        };
        most.request(&[KEY.to_owned()]).unwrap();
    }

    #[test]
    fn a_secret_key_leaves_the_field_it_was_typed_into_and_no_other() {
        let nsec = format!("NSEC1{}", "Q".repeat(58));
        let mut form = good();
        assert!(!form.drop_secrets());
        form.description = format!("my key is {nsec}, keep it");
        assert!(form.drop_secrets());
        assert_eq!(form.description, "");
        assert_eq!(
            (form.package.as_str(), form.title.as_str()),
            ("/srv/bunny.pkg", "A title")
        );
        for field in 0..4 {
            let mut form = good();
            *[
                &mut form.package,
                &mut form.title,
                &mut form.description,
                &mut form.tags,
            ][field] = nsec.to_lowercase();
            assert!(form.drop_secrets(), "{field}");
            assert!(!format!("{form:?}").contains("nsec1"), "{field}");
        }
    }
}
