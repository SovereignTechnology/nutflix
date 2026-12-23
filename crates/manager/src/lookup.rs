//! The Library's Add field, and what a lookup found of one creator: tick some, and the node
//! is asked for them one at a time. What is typed is never echoed in a notice, and what may
//! be a secret key is neither sent nor kept.

use std::collections::HashSet;

use eframe::egui::{self, Button, Checkbox, RichText, TextEdit};

use crate::app::App;
use crate::proto::{self, Call, Lookup, cap};
use crate::state::{self, Creator, short_npub};
use crate::{npub, text};

const SEEDING_OFF: &str = "Seeding is off: turn it on in Options to add videos.";

/// What the Add field holds.
#[derive(Debug, PartialEq, Eq)]
enum Typed {
    /// A video's address.
    Video(String),
    /// A creator's npub.
    Creator(String),
    /// What is, or may be, a secret key, and what to say of it.
    Secret(&'static str),
    /// Neither, and what to say of it.
    Neither(&'static str),
}

fn typed(s: &str) -> Typed {
    // Other programs copy an npub as `nostr:npub1…` (NIP-21).
    let s = s.trim();
    let s = s.strip_prefix("nostr:").unwrap_or(s);
    if proto::holds_nsec_text(s) {
        Typed::Secret(
            "That was a secret key (nsec): it was not sent. Paste a video's address or a creator's npub.",
        )
    } else if npub::key(s).is_some() {
        Typed::Creator(s.to_owned())
    } else if state::plain(s) {
        Typed::Video(s.to_owned())
    } else if proto::holds_key(s) {
        // 64 hex digits outside an address: the public key and the secret one look the same.
        Typed::Secret(
            "A key in hex may be a secret one: it was not sent. Paste the creator's npub (npub1…).",
        )
    } else if s.starts_with("npub1") {
        Typed::Neither("That npub is cut short or mistyped: copy it again.")
    } else {
        Typed::Neither("That is neither a video's address (38504:…) nor a creator's npub (npub1…).")
    }
}

/// Whether what is in the Add field is, or may be, a secret key.
pub fn may_be_secret(s: &str) -> bool {
    matches!(typed(s), Typed::Secret(_))
}

/// Whether `s` may hold what is left of a secret key that is being deleted: many characters in
/// a row that a key is written in, outside a whole address or npub.
pub fn may_be_part(s: &str) -> bool {
    /// Fewer than these say too little of a key to matter.
    const PART: usize = 16;
    if matches!(typed(s), Typed::Video(_) | Typed::Creator(_)) {
        return false;
    }
    let mut run = 0;
    s.bytes().any(|b| {
        let b = b.to_ascii_lowercase();
        let of_a_key = b.is_ascii_hexdigit() || npub::ALPHABET.contains(&b);
        run = if of_a_key { run + 1 } else { 0 };
        run >= PART
    })
}

/// The Add row: an address is added, an npub looked up.
pub fn add_row(app: &mut App, ui: &mut egui::Ui) {
    let creator = matches!(typed(&app.add), Typed::Creator(_));
    if !creator && app.network.as_deref().is_some_and(proto::holds_key) {
        // The Network field is not drawn now: no key stays behind in it.
        app.network = None;
    }
    let seeding_off = app.state.seeding_off();
    ui.horizontal(|ui| {
        let l = ui.label("Add");
        ui.add(
            TextEdit::singleline(&mut app.add)
                .hint_text("a video's address (38504:…) or a creator's npub")
                .desired_width(440.0),
        )
        .labelled_by(l.id);
        let (name, can) = if creator {
            let free = !app.state.waiting("lookup", "");
            ("Look up", app.state.offers(cap::LOOKUP) && free)
        } else {
            let can = app.state.offers(cap::LIBRARY) && !seeding_off;
            ("Download and seed", can)
        };
        let can = can && !app.add.trim().is_empty();
        if ui.add_enabled(can, Button::new(name)).clicked() {
            submit(app);
        }
    });
    if creator {
        ui.horizontal(|ui| {
            let l = ui.label("Network");
            let mut network = match &app.network {
                Some(typed) => typed.clone(),
                None => app.state.network().to_owned(),
            };
            let field = ui
                .add(TextEdit::singleline(&mut network).desired_width(160.0))
                .labelled_by(l.id);
            if field.changed() {
                app.network = Some(network);
            }
            let note = if app.state.up() && !app.state.offers(cap::LOOKUP) {
                "This node cannot look up a creator."
            } else {
                "The node's relays see which creator you ask about."
            };
            ui.label(RichText::new(note).weak());
        });
    }
    // What a lookup found says it itself, beside its own button.
    if seeding_off && app.state.creator.is_none() {
        ui.label(RichText::new(SEEDING_OFF).weak());
    }
    if app.state.waiting("lookup", "") {
        ui.label(RichText::new("Looking up the creator…").weak());
    }
    waiting_row(app, ui);
}

/// The Add field's button.
fn submit(app: &mut App) {
    match typed(&app.add) {
        Typed::Video(a) => {
            app.add.clear();
            // Before what was ticked earlier: this one is asked for now.
            if app.state.adding() != Some(a.as_str()) {
                app.queue.retain(|q| *q != a);
                app.queue.push_front(a);
            }
        }
        Typed::Creator(npub) => {
            let typed = app.network.as_deref().unwrap_or(app.state.network());
            let namespace = typed.trim().to_owned();
            if proto::holds_key(&namespace) {
                app.network = None;
                let said = "That may be a secret key: it was not sent. A network's name is like nfx:testnet:1.";
                app.state.notice(said, true);
                return;
            }
            let call = Call::Lookup(Lookup {
                npub,
                namespace,
                cursor: None,
            });
            if call.check().is_err() {
                let said = "That is no network's name, such as nfx:testnet:1";
                app.state.notice(said, true);
                return;
            }
            app.picked.clear();
            app.send(call);
        }
        Typed::Secret(said) => {
            app.add.clear();
            app.state.notice(said, true);
        }
        Typed::Neither(said) => app.state.notice(said, true),
    }
}

/// The video the node is being asked for, and those after it.
fn waiting_row(app: &mut App, ui: &mut egui::Ui) {
    let rest = app.queue.len();
    let asked = app.state.adding().map(state::id);
    if rest == 0 && asked.is_none() {
        return;
    }
    let mut said = Vec::new();
    if let Some(id) = asked {
        said.push(format!(
            "Asking the node for “{id}”: it looks for a seeder for up to a minute."
        ));
    }
    if rest > 0 {
        said.push(match app.state.adds_wait() {
            Some(why) => format!("Still to ask for: {rest}. {why}"),
            None => format!("Still to ask for: {rest}, one at a time while this window is open."),
        });
    }
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new(said.join(" ")).weak());
        if rest > 0 && ui.small_button("Stop the rest").clicked() {
            app.queue.clear();
        }
    });
}

/// What the lookup found, in place of the library. False once it is closed.
pub fn results(app: &mut App, ui: &mut egui::Ui, c: &Creator) -> bool {
    let mut open = true;
    let seeding_off = app.state.seeding_off();
    let can = app.state.offers(cap::LIBRARY) && !seeding_off;
    // Those the node is being asked for, or will be.
    let asked = app.state.adding().map(str::to_owned);
    let on_its_way: HashSet<String> = app.queue.iter().chain(&asked).cloned().collect();
    // Ticked, and still to be asked for.
    let chosen: Vec<String> = c
        .videos
        .iter()
        .filter(|o| app.picked.contains(&o.a) && !o.held && !on_its_way.contains(&o.a))
        .map(|o| o.a.clone())
        .collect();
    ui.horizontal(|ui| {
        ui.heading("Videos of");
        ui.monospace(short_npub(&c.npub)).on_hover_text(&c.npub);
        ui.label(format!(
            "on {}",
            text::line(&c.namespace, proto::limit::NAMESPACE)
        ));
    });
    ui.horizontal(|ui| {
        let name = format!("Download and seed ({})", chosen.len());
        let ready = can && !chosen.is_empty();
        if ui.add_enabled(ready, Button::new(name)).clicked() {
            app.picked.clear();
            app.queue.extend(chosen);
        }
        if ui.button("Close").clicked() {
            // The npub is still in the field: it goes with what it found.
            if typed(&app.add) == Typed::Creator(c.npub.clone()) {
                app.add.clear();
            }
            app.picked.clear();
            open = false;
        }
        if seeding_off {
            ui.label(RichText::new(SEEDING_OFF).weak());
        }
    });
    ui.separator();
    if c.videos.is_empty() && !c.incomplete && c.next.is_none() {
        let said = "The relays that answered have no video of this creator on this network.";
        ui.label(RichText::new(said).weak());
    }
    for o in &c.videos {
        let on_its_way = on_its_way.contains(&o.a);
        let mut ticked = app.picked.contains(&o.a) && !o.held;
        // By address: two videos may have one title.
        let row = ui.push_id(&o.a, |ui| {
            ui.add_enabled(
                can && !o.held && !on_its_way,
                Checkbox::new(&mut ticked, &o.title),
            )
        });
        if row.inner.changed() {
            if ticked {
                app.picked.insert(o.a.clone());
            } else {
                app.picked.remove(&o.a);
            }
        }
        let place = if o.held {
            Some("in your library")
        } else if asked.as_ref() == Some(&o.a) {
            Some("asking the node…")
        } else if on_its_way {
            Some("waiting")
        } else {
            None
        };
        ui.horizontal(|ui| {
            ui.add_space(22.0);
            let id = o.id();
            let facts: Vec<&str> = [o.day.as_deref(), Some(id.as_str()), place]
                .into_iter()
                .flatten()
                .collect();
            ui.label(RichText::new(facts.join(" · ")).small().weak());
        });
        if let Some(why) = &o.refused {
            ui.horizontal_wrapped(|ui| {
                ui.add_space(22.0);
                ui.label(RichText::new(why).color(ui.visuals().error_fg_color));
            });
        }
    }
    if c.incomplete && c.next.is_none() {
        let said = "The creator may have more videos than the node read.";
        ui.label(RichText::new(said).weak());
    }
    if let Some(next) = &c.next {
        let free = app.state.offers(cap::LOOKUP) && !app.state.waiting("lookup", "");
        if ui.add_enabled(free, Button::new("Show more")).clicked() {
            app.send(Call::Lookup(Lookup {
                npub: c.npub.clone(),
                namespace: c.namespace.clone(),
                cursor: Some(next.clone()),
            }));
        }
    }
    open
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_typed_is_told_apart_and_a_key_that_may_be_secret_never_goes_on() {
        let fake = crate::fake::Fake::new();
        let npub = fake.creator().to_owned();
        let a = fake.videos()[0].a.clone();
        // One letter of an npub mistyped: no creator is looked up by it.
        let mistyped = format!(
            "{}{}",
            &npub[..62],
            if npub.ends_with('q') { 'p' } else { 'q' }
        );
        assert_eq!(typed(&a), Typed::Video(a.clone()));
        assert_eq!(typed(&format!("  {a}\n")), Typed::Video(a.clone()));
        assert_eq!(typed(&npub), Typed::Creator(npub.clone()));
        assert_eq!(
            typed(&format!("nostr:{npub} ")),
            Typed::Creator(npub.clone())
        );
        // An nsec, whatever stands around it and in any case; and 64 hex digits.
        for secret in [
            format!("nsec1{}", "q".repeat(58)),
            format!("NSEC1{}", "Q".repeat(58)),
            format!("nostr:nsec1{}", "q".repeat(58)),
            format!("{a}nsec1{}", "q".repeat(58)),
            "ab".repeat(32),
            format!("key {}", "AB".repeat(32)),
        ] {
            assert!(matches!(typed(&secret), Typed::Secret(_)), "{secret}");
        }
        for neither in [
            "",
            "bunny",
            "https://example.com/38504:x",
            &npub[..40],
            &mistyped,
            &a.replacen("38504:", "30023:", 1)[..40],
            &format!("38504:{}:x y", "a".repeat(12)),
        ] {
            assert!(matches!(typed(neither), Typed::Neither(_)), "{neither}");
        }
        // What is left of a secret key deleted by hand is known by its length alone; an
        // address and an npub are not taken for one.
        let left = "Q".repeat(58);
        for part in [&left, &left[..16], &format!("my key {left}")] {
            assert!(may_be_part(part), "{part}");
        }
        for none in ["", &left[..15], "big buck bunny", &a, &npub] {
            assert!(!may_be_part(none), "{none}");
        }
        // Never a word of what was typed in what is said of it.
        for said in [typed("bunny"), typed(&"ab".repeat(32))] {
            let (Typed::Secret(said) | Typed::Neither(said)) = said else {
                panic!("{said:?}");
            };
            assert!(!said.contains("bunny") && !said.contains("abab"));
        }
    }
}
