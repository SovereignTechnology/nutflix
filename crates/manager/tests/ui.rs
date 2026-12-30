//! The window, drawn headless (`egui_kittest`) over a node in memory: what it shows, and
//! exactly which requests a click sends. The harness panics on any character the Go fonts
//! cannot draw, so these also prove the window's own words fit its fonts.

use eframe::egui::{self, Key, Modifiers};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable as _;
use nutflix_manager::app::{App, Confirm, Tab, Target};
use nutflix_manager::fake::Fake;
use nutflix_manager::harden::Hardened;
use nutflix_manager::proto::{
    self, Call, ErrorCode, Found, Hello, HelloOk, List, Lookup, LookupOk, Publish, Reason, Remove,
    SettingsPatch, SettingsSet, State, StatusOk, Video, VideoRef,
};
use nutflix_manager::state::short_npub;
use nutflix_manager::worker::{Msg, Refusal};

/// Give the window what `call` gets from `fake`, as the worker would.
fn feed(app: &mut App, fake: &mut Fake, call: Call) {
    let value = fake.answer(&call).expect("the fake answers");
    let msg = match call {
        Call::Hello(_) => Msg::Up(serde_json::from_value(value).unwrap()),
        call => Msg::Answer {
            call,
            result: Ok(value),
            polled: true,
        },
    };
    app.state.reduce(msg);
}

/// A window connected to `fake`, its library and options read.
fn connected(mut fake: Fake, tab: Tab) -> (App, Fake) {
    let mut app = App::detached(Target::Demo, Hardened::default());
    let hello = Hello {
        proto: proto::PROTO,
        client: "test".into(),
    };
    feed(&mut app, &mut fake, Call::Hello(hello));
    // As the worker does: only what the node offers.
    if app.state.offers(proto::cap::LIBRARY) {
        feed(&mut app, &mut fake, Call::Status);
        feed(&mut app, &mut fake, Call::List(List::default()));
    }
    if app.state.offers(proto::cap::SETTINGS) {
        feed(&mut app, &mut fake, Call::SettingsGet);
    }
    app.tab = tab;
    (app, fake)
}

fn harness(app: App) -> Harness<'static, App> {
    Harness::builder()
        .with_size(egui::vec2(1100.0, 760.0))
        .with_context_setup(nutflix_manager::theme::install)
        .build_ui_state(|ui, app: &mut App| app.draw(ui), app)
}

/// In a window of the size it opens at, titles are read in one line, every button of a row is in
/// it, and a notice too long for the foot ends inside it.
#[test]
fn titles_and_notices_fit_the_window_as_it_opens() {
    let (mut app, _) = connected(Fake::new(), Tab::Library);
    let [width, height] = nutflix_manager::app::SIZE;
    let long = "The node cannot do that now. ".repeat(12);
    app.state.notice(long.trim_end(), true);
    let mut h = Harness::builder()
        .with_size(egui::vec2(width, height))
        .with_context_setup(nutflix_manager::theme::install)
        .build_ui_state(|ui, app: &mut App| app.draw(ui), app);
    h.run();
    let line = h.get_by_label("Title").rect().height();
    let title = h.get_by_label("A video nobody seeds").rect();
    assert!(title.height() < 1.5 * line, "{title:?}");
    for button in h.get_all_by_label("Copy address") {
        assert!(button.rect().right() <= width, "{:?}", button.rect());
    }
    let notice = h.get_by_label(long.trim_end()).rect();
    assert!(
        notice.right() <= width && notice.height() < 1.5 * line,
        "{notice:?}"
    );
}

/// So does the longest line of the overview: what the sandbox does not hold on X11 is its end.
#[test]
fn the_overview_is_read_whole_in_the_window_as_it_opens() {
    let inside = Hardened {
        sandbox: nutflix_manager::sandbox::Sandbox::On {
            landlock: 7,
            calls: true,
            x11: true,
        },
        ..Hardened::default()
    };
    let mut app = App::detached(Target::Demo, inside);
    let why = "the node said something long. ".repeat(12);
    app.state.reduce(Msg::Down(why.trim_end().into()));
    let [width, height] = nutflix_manager::app::SIZE;
    let mut h = Harness::builder()
        .with_size(egui::vec2(width, height))
        .with_context_setup(nutflix_manager::theme::install)
        .build_ui_state(|ui, app: &mut App| app.draw(ui), app);
    h.run();
    for line in [
        "type into your other windows (X11, Landlock 7)",
        "not connected: the node said",
    ] {
        let line = h.get_by_label_contains(line).rect();
        assert!(line.right() <= width, "{line:?}");
    }
}

/// Click the button `name`: the last one drawn, which is a dialog's while one is open.
fn click(h: &mut Harness<'static, App>, name: &str) {
    h.get_all_by_label(name).last().unwrap().click();
    h.run();
}

/// Answer the one request the window has sent as `fake` does, and return it.
fn serve(h: &mut Harness<'static, App>, fake: &mut Fake) -> Call {
    let sent = h.state_mut().take_sent();
    let [call] = sent.as_slice() else {
        panic!("not one request: {sent:?}");
    };
    feed(h.state_mut(), fake, call.clone());
    h.run();
    call.clone()
}

/// The request `call`, refused by the node with `code`.
fn refuse(h: &mut Harness<'static, App>, call: Call, code: ErrorCode) {
    h.state_mut().state.reduce(Msg::Answer {
        call,
        result: Err(Refusal {
            code: Some(code),
            ..Refusal::default()
        }),
        polled: false,
    });
    h.run();
}

/// A window that has looked up the fake's creator, whose videos it shows.
fn looked_up(fake: Fake) -> (Harness<'static, App>, Fake) {
    let (app, mut fake) = connected(fake, Tab::Library);
    let npub = fake.creator().to_owned();
    let mut h = harness(app);
    h.state_mut().add = format!(" nostr:{npub} ");
    h.run();
    h.get_by_label("The node's relays see which creator you ask about.");
    click(&mut h, "Look up");
    h.get_by_label("Looking up the creator…");
    let asked = Lookup {
        npub,
        namespace: "nfx:testnet:1".into(),
        cursor: None,
    };
    assert_eq!(serve(&mut h, &mut fake), Call::Lookup(asked));
    (h, fake)
}

/// What a video's row says of the bytes sent: a dash for a node that does not count them, not 0.
#[test]
fn what_was_sent_is_shown_and_unknown_is_not_nothing() {
    let (app, _) = connected(Fake::new(), Tab::Library);
    assert_eq!(app.state.rows[0].sent, Some(7 << 30));
    let mut h = harness(app);
    h.get_by_label("Sent");
    h.get_by_label("7.0 GiB");
    let dashes = h.query_all_by_label("–").count();
    h.state_mut().state.rows[0].sent = None;
    h.run();
    assert!(h.query_by_label("7.0 GiB").is_none());
    assert_eq!(h.query_all_by_label("–").count(), dashes + 1);
}

/// The address of the fake creator's video `id`, in the library or not.
fn published(h: &Harness<'static, App>, id: &str) -> String {
    let c = h.state().state.creator.as_ref().expect("a creator shown");
    let found = c.videos.iter().find(|o| o.id() == id);
    found.unwrap_or_else(|| panic!("no video {id}")).a.clone()
}

/// The address of the fake's video `id`. Its creator is drawn afresh for each fake.
fn address(fake: &Fake, id: &str) -> String {
    let a = fake
        .videos()
        .iter()
        .find(|v| v.a.ends_with(&format!(":nfx:testnet:1:{id}")))
        .map(|v| v.a.clone())
        .unwrap_or_else(|| panic!("no video {id}"));
    assert!(fake.video(&a).is_some(), "{a}");
    a
}

#[test]
fn the_library_shows_titles_cleaned_and_never_raw() {
    let (app, _) = connected(Fake::new(), Tab::Library);
    let h = harness(app);
    h.get_by_label("Big Buck Bunny");
    // "Holiday\u{202e}gpj.exe \u{200b}\u{7}" as sent: the override that would show it as
    // "Holidayexe.jpg" is gone, and so are the invisible and control characters.
    h.get_by_label("Holidaygpj.exe");
    for raw in ["\u{202e}", "\u{200b}", "\u{7}"] {
        assert!(h.query_by_label_contains(raw).is_none(), "{raw:?} drawn");
    }
    // The filter, and the row that is downloading.
    assert_eq!(h.get_all_by_label("Downloading").count(), 2);
    h.get_by_label("Failed");
}

#[test]
fn a_huge_hostile_title_is_cut_to_one_short_line() {
    let (mut app, _) = connected(Fake::new(), Tab::Library);
    let title = format!("{}\u{202e}\n{}", "A".repeat(10_000), "B".repeat(10_000));
    let video = Video {
        a: format!("38504:{}:nfx:testnet:1:huge", "ab".repeat(32)),
        title,
        state: State::Fetching,
        detail: Some("\u{1b}[31mred\u{1b}[0m".into()),
        paused: false,
        reasons: vec![Reason::Downloaded],
        size: 100,
        held: 1_000_000,
        received: 0,
        sent: None,
        seeders: 1,
        added_at: 0,
    };
    let list = proto::ListOk {
        rev: 9,
        videos: Some(vec![video]),
        ..Default::default()
    };
    app.state.reduce(Msg::Answer {
        call: Call::List(List::default()),
        result: Ok(serde_json::to_value(list).unwrap()),
        polled: true,
    });
    let row = &app.state.rows[0];
    assert_eq!(row.title.chars().count(), nutflix_manager::text::TITLE);
    assert!(row.title.ends_with('…') && !row.title.contains('B'));
    assert_eq!(row.detail.as_deref(), Some("[31mred[0m"));
    // More held than the whole is shown as the whole.
    assert_eq!(row.progress(), Some(1.0));
    let h = harness(app);
    h.get_by_label_contains("AAAA");
}

#[test]
fn pause_sends_one_request_and_its_buttons_wait_for_the_answer() {
    let (app, fake) = connected(Fake::new(), Tab::Library);
    let bunny = address(&fake, "big-buck-bunny");
    let mut h = harness(app);
    h.get_all_by_label("Pause").next().unwrap().click();
    h.run();
    assert_eq!(
        h.state_mut().take_sent(),
        [Call::Pause(VideoRef { a: bunny.clone() })]
    );
    assert!(h.state().state.busy(&bunny));
    // Its row's buttons are off until the answer: a second click sends nothing.
    h.get_all_by_label("Pause").next().unwrap().click();
    h.run();
    assert_eq!(h.state_mut().take_sent(), []);
}

#[test]
fn remove_asks_first_and_deletes_files_only_when_ticked() {
    let (app, fake) = connected(Fake::new(), Tab::Library);
    let bunny = address(&fake, "big-buck-bunny");
    let salt = address(&fake, "salt-flats");
    let mut h = harness(app);

    // A video published from this node: its files stay, and there is no box to tick.
    h.get_all_by_label("Remove…").next().unwrap().click();
    h.run();
    h.get_by_label("Remove this video?");
    h.get_by_label("It was published from this node: its files stay.");
    assert!(h.query_by_label_contains("Also delete").is_none());
    h.get_by_label("Remove").click();
    h.run();
    assert_eq!(
        h.state_mut().take_sent(),
        [Call::Remove(Remove {
            a: bunny,
            delete_files: false
        })]
    );
    assert!(h.query_by_label("Remove this video?").is_none());

    // Cancel sends nothing.
    h.get_all_by_label("Remove…").nth(1).unwrap().click();
    h.run();
    h.get_by_label("Cancel").click();
    h.run();
    assert_eq!(h.state_mut().take_sent(), []);

    // Another: the box starts unticked, and ticking it is what deletes.
    h.get_all_by_label("Remove…").nth(1).unwrap().click();
    h.run();
    h.get_by_label_contains("Also delete its files").click();
    h.run();
    h.get_by_label("Remove").click();
    h.run();
    assert_eq!(
        h.state_mut().take_sent(),
        [Call::Remove(Remove {
            a: salt,
            delete_files: true
        })]
    );
}

#[test]
fn add_sends_the_address_and_never_a_secret_key() {
    let (app, _) = connected(Fake::new(), Tab::Library);
    let mut h = harness(app);
    let a = format!("38504:{}:nfx:testnet:1:new", "cd".repeat(32));
    h.state_mut().add = a.clone();
    h.run();
    h.get_by_label("Download and seed").click();
    h.run();
    assert_eq!(h.state_mut().take_sent(), [Call::Add(VideoRef { a })]);
    assert!(h.state().add.is_empty());

    let nsec = format!("nsec1{}", "q".repeat(58));
    h.state_mut().add = nsec.clone();
    h.run();
    h.get_by_label("Download and seed").click();
    h.run();
    assert_eq!(h.state_mut().take_sent(), []);
    assert!(h.state().add.is_empty(), "the key stays in the field");
    let notice = &h.state().state.notices.back().unwrap().text;
    assert!(notice.contains("secret key") && !notice.contains(&nsec[..12]));
}

#[test]
fn options_send_only_what_changed_and_pinned_ones_are_read_only() {
    let fake = Fake::new().pinning(&[proto::setting::RELAYS]);
    let (app, _) = connected(fake, Tab::Options);
    let mut h = harness(app);
    h.get_by_label("fixed on the node's command line");
    h.get_by_label_contains("This node seeds what you watch and download.");
    // Nothing edited: nothing to save.
    h.get_by_label("Save and restart node").click();
    h.run();
    assert_eq!(h.state_mut().take_sent(), []);

    h.get_by_label("Seed what this node holds").click();
    h.run();
    h.get_by_label("Save and restart node").click();
    h.run();
    assert_eq!(
        h.state_mut().take_sent(),
        [Call::SettingsSet(SettingsSet {
            settings: SettingsPatch {
                seeding: Some(false),
                ..Default::default()
            }
        })]
    );
}

#[test]
fn after_a_save_the_form_shows_what_the_node_reports_and_has_nothing_to_save() {
    let (app, mut fake) = connected(Fake::new(), Tab::Options);
    let mut h = harness(app);
    h.get_by_label("Seed what this node holds").click();
    h.run();
    h.get_by_label("Save and restart node").click();
    h.run();
    let sent = h.state_mut().take_sent();
    assert_eq!(sent.len(), 1);
    // The node saves, restarts, and reports the saved value.
    let saved = sent.into_iter().next().unwrap();
    feed(h.state_mut(), &mut fake, saved);
    feed(h.state_mut(), &mut fake, Call::SettingsGet);
    h.run();
    assert!(!nutflix_manager::screens::edited(&h.state().form));
    assert!(!h.state().form.seeding);
    h.get_by_label("Save and restart node").click();
    h.run();
    assert_eq!(h.state_mut().take_sent(), []);
}

#[test]
fn the_form_waits_from_a_save_until_the_node_says_what_it_has_after_it() {
    let (app, mut fake) = connected(Fake::new(), Tab::Options);
    let mut h = harness(app);
    // Seeding off, saved.
    h.get_by_label("Seed what this node holds").click();
    h.run();
    h.get_by_label("Save and restart node").click();
    h.run();
    let saved = h.state_mut().take_sent().pop().unwrap();
    h.run();
    h.get_by_label_contains("Saving…");
    // Until the node has read the options back, the form takes no edit: seeding back on
    // and a new cap, typed now, would be measured against what the node no longer has.
    h.get_by_label("Seed what this node holds").click();
    h.run();
    assert!(!h.state().form.seeding);
    feed(h.state_mut(), &mut fake, saved);
    h.run();
    h.get_by_label("Seed what this node holds").click();
    h.run();
    assert!(!h.state().form.seeding);
    assert!(h.state().state.saving());
    feed(h.state_mut(), &mut fake, Call::SettingsGet);
    h.run();
    assert!(!h.state().state.saving());
    assert!(h.query_by_label_contains("Saving…").is_none());
    // Now the same edits are measured against what the node has: both are sent.
    h.get_by_label("Seed what this node holds").click();
    h.state_mut().form.cap_gib = "60".into();
    h.run();
    h.get_by_label("Save and restart node").click();
    h.run();
    assert_eq!(
        h.state_mut().take_sent(),
        [Call::SettingsSet(SettingsSet {
            settings: SettingsPatch {
                cap_bytes: Some(60 << 30),
                seeding: Some(true),
                ..Default::default()
            }
        })]
    );
}

#[test]
fn options_the_node_refused_to_give_say_so() {
    let (mut app, _) = connected(Fake::new().without(proto::cap::SETTINGS), Tab::Options);
    // As a node that offers settings and refused the first read.
    let mut hello = app.state.hello.clone().unwrap();
    hello.caps.push(proto::cap::SETTINGS.into());
    app.state.reduce(Msg::Up(hello));
    app.state.reduce(Msg::Answer {
        call: Call::SettingsGet,
        result: Err(nutflix_manager::worker::Refusal {
            code: Some(proto::ErrorCode::Internal),
            field: None,
            text: "the node failed".into(),
        }),
        polled: true,
    });
    let h = harness(app);
    h.get_by_label("The node did not give its options (the node failed); asking again.");
    assert!(h.query_by_label("Reading the node's options…").is_none());
}

#[test]
fn an_address_is_copied_whole_or_not_at_all() {
    use nutflix_manager::screens::copyable;
    let long = format!(
        "38504:{}:nfx:testnet:1:{}",
        "ab".repeat(32),
        "v".repeat(300)
    );
    assert!(long.chars().count() > nutflix_manager::text::ADDRESS);
    assert_eq!(copyable(&long).as_deref(), Some(long.as_str()));
    for bad in [
        format!("38504:{}:nfx:testnet:1:x\u{202e}y", "ab".repeat(32)),
        format!("38504:{}:nfx:testnet:1:x y", "ab".repeat(32)),
        "https://example.com/38504:x".to_owned(),
        format!("38504:{}", "a".repeat(proto::limit::ADDRESS)),
    ] {
        assert_eq!(copyable(&bad), None, "{bad:?}");
    }
}

#[test]
fn a_bad_storage_cap_is_refused_before_anything_is_sent() {
    let (app, _) = connected(Fake::new(), Tab::Options);
    let mut h = harness(app);
    h.state_mut().form.cap_gib = "0.5".into();
    h.run();
    h.get_by_label("Save and restart node").click();
    h.run();
    assert_eq!(h.state_mut().take_sent(), []);
    let notice = &h.state().state.notices.back().unwrap();
    assert!(notice.bad && notice.text.starts_with("Not saved: the storage cap is"));
}

#[test]
fn a_node_without_settings_shows_no_form() {
    let (app, _) = connected(Fake::new().without(proto::cap::SETTINGS), Tab::Options);
    let h = harness(app);
    h.get_by_label("This node does not take options from the window.");
    assert!(h.query_by_label("Save and restart node").is_none());
}

#[test]
fn stopping_the_node_asks_first() {
    let (app, _) = connected(Fake::new(), Tab::Overview);
    let mut h = harness(app);
    h.get_by_label("Stop node…").click();
    h.run();
    h.get_by_label("Stop the node?");
    h.get_by_label("Cancel").click();
    h.run();
    assert_eq!(h.state_mut().take_sent(), []);
    h.get_by_label("Stop node…").click();
    h.run();
    h.get_by_label("Stop node").click();
    h.run();
    assert_eq!(h.state_mut().take_sent(), [Call::Shutdown]);
}

#[test]
fn the_wallet_is_not_in_this_build() {
    let (app, _) = connected(Fake::new(), Tab::Wallet);
    let h = harness(app);
    h.get_by_label_contains("Payments are not in this build.");
}

#[test]
fn the_own_node_form_checks_relays_and_refuses_a_secret_key() {
    let dir = std::env::temp_dir().join(format!("nutflix-manager-ui-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    nutflix_manager::node::private_dir(&dir).unwrap();
    let app = App::detached(Target::Own(dir.clone()), Hardened::default());
    let mut h = harness(app);
    h.get_by_label("Start your own node");
    h.get_by_label_contains("its IP address and the list of videos it seeds are public");
    // It shows no node, and nothing that would need one.
    for name in ["Overview", "Library", "Publish", "Options", "connecting"] {
        assert!(h.query_by_label(name).is_none(), "{name}");
    }
    h.get_by_label_contains("no sandbox, since it starts programs; it shows no node");

    h.get_by_label("Start my node").click();
    h.run();
    h.get_by_label("give at least one relay");

    let nsec = format!("nsec1{}", "q".repeat(58));
    h.state_mut().start.relays = nsec.clone();
    h.run();
    h.get_by_label("Start my node").click();
    h.run();
    assert!(h.state().start.relays.is_empty());
    h.get_by_label_contains("That was a secret key (nsec)");
    // Typed where the folder goes, it is taken out of that field, and only that one.
    h.state_mut().start.relays = "wss://relay.example".into();
    h.state_mut().start.store = nsec.clone();
    h.run();
    h.get_by_label("Start my node").click();
    h.run();
    assert!(h.state().start.store.is_empty());
    assert_eq!(h.state().start.relays, "wss://relay.example");
    h.get_by_label_contains("That was a secret key (nsec)");
    // Nothing was saved or started.
    assert!(nutflix_manager::node::load(&dir).is_none());
    assert!(!dir.join("run").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_setup_the_node_would_refuse_never_replaces_the_one_kept() {
    let dir = std::env::temp_dir().join(format!(
        "nutflix-manager-ui-relative-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    nutflix_manager::node::private_dir(&dir).unwrap();
    let kept = nutflix_manager::node::Setup {
        store: "/srv/videos".into(),
        relays: vec!["wss://relay.example".into()],
    };
    nutflix_manager::node::save(&dir, &kept).unwrap();
    let app = App::detached(Target::Own(dir.clone()), Hardened::default());
    let mut h = harness(app);
    assert_eq!(h.state().start.store, "/srv/videos");
    h.state_mut().start.store = "relative".into();
    h.run();
    h.get_by_label("Start my node").click();
    h.run();
    h.get_by_label_contains("must be an absolute path");
    // The setup kept is the one the node took, for the next window to fill the form from.
    assert_eq!(nutflix_manager::node::load(&dir), Some(kept));
    assert!(!dir.join("run").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn options_from_before_a_reconnect_are_not_shown_as_the_node_s() {
    let (mut app, _) = connected(Fake::new(), Tab::Options);
    assert!(app.state.settings.is_some());
    // The node came back, perhaps restarted with other options, and refused the first read.
    let hello = app.state.hello.clone().unwrap();
    app.state.reduce(Msg::Down("gone".into()));
    app.state.reduce(Msg::Up(hello));
    app.state.reduce(Msg::Answer {
        call: Call::SettingsGet,
        result: Err(nutflix_manager::worker::Refusal {
            code: Some(proto::ErrorCode::Unavailable),
            field: None,
            text: "the node cannot do it now".into(),
        }),
        polled: true,
    });
    let h = harness(app);
    h.get_by_label("The node did not give its options (the node cannot do it now); asking again.");
    assert!(h.query_by_label("Save and restart node").is_none());
    assert!(h.query_by_label("Seed what this node holds").is_none());
}

#[test]
fn an_edit_made_before_a_reconnect_is_kept_on_top_of_what_the_node_has_now() {
    // Seeding on and a 50 GiB cap; the cap is edited to 60.
    let (app, mut fake) = connected(Fake::new(), Tab::Options);
    let mut h = harness(app);
    h.state_mut().form.cap_gib = "60".into();
    h.run();
    // The node comes back with seeding off, set elsewhere meanwhile.
    fake.answer(&Call::SettingsSet(SettingsSet {
        settings: SettingsPatch {
            seeding: Some(false),
            ..Default::default()
        },
    }))
    .unwrap();
    let hello = h.state().state.hello.clone().unwrap();
    h.state_mut().state.reduce(Msg::Down("gone".into()));
    h.run();
    h.state_mut().state.reduce(Msg::Up(hello));
    h.run();
    feed(h.state_mut(), &mut fake, Call::SettingsGet);
    h.run();
    // The edit is kept; the field not edited shows what the node has now.
    assert_eq!(h.state().form.cap_gib, "60");
    assert!(!h.state().form.seeding);
    // So a save sends the edit alone, and leaves the node with what the form shows.
    h.get_by_label("Save and restart node").click();
    h.run();
    assert_eq!(
        h.state_mut().take_sent(),
        [Call::SettingsSet(SettingsSet {
            settings: SettingsPatch {
                cap_bytes: Some(60 << 30),
                ..Default::default()
            }
        })]
    );
}

#[test]
fn a_node_that_ends_before_it_is_up_says_how_and_can_be_started_again() {
    let dir = std::env::temp_dir().join(format!("nutflix-manager-ui-ended-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    nutflix_manager::node::private_dir(&dir).unwrap();
    let mut app = App::detached(Target::Own(dir.clone()), Hardened::default());
    // As `start` leaves it: a node in the background that ends at once.
    let mut cmd = std::process::Command::new("/bin/sh");
    cmd.args(["-c", "exit 3"]);
    let launched = nutflix_manager::node::launch(cmd, || {}).unwrap();
    app.start.launched = Some(launched.clone());
    let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while launched.ended().is_none() && std::time::Instant::now() < until {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let mut h = harness(app);
    h.run();
    assert!(h.query_by_label_contains("Starting your node").is_none());
    let log = nutflix_manager::node::log(&dir).display().to_string();
    h.get_by_label(&format!(
        "Your node stopped before it was up (exit status: 3). Its log: {log}"
    ));
    assert!(h.state().start.launched.is_none());
    // The form is back, to start it again.
    h.get_by_label("Start my node");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_node_starting_shows_its_log_and_not_the_form() {
    let dir = std::env::temp_dir().join(format!(
        "nutflix-manager-ui-starting-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    nutflix_manager::node::private_dir(&dir).unwrap();
    let mut app = App::detached(Target::Own(dir.clone()), Hardened::default());
    // A node started and not yet ended, whatever the machine's timing.
    app.start.launched = Some(nutflix_manager::node::Launched::default());
    let h = harness(app);
    h.get_by_label_contains("Starting your node");
    assert!(h.query_by_label("Start my node").is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

/// A window outside its sandbox starts the node and shows none: once one is up, it makes room
/// for a window that is inside. One inside starts nothing, and says how to.
#[test]
fn a_window_starts_a_node_or_shows_one_and_never_both() {
    let dir = std::env::temp_dir().join(format!("nutflix-manager-ui-again-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    nutflix_manager::node::private_dir(&dir).unwrap();
    nutflix_manager::node::private_dir(&dir.join("run")).unwrap();
    let app = App::detached(Target::Own(dir.clone()), Hardened::default());
    let again = app.again.clone().unwrap();
    let up = || again.load(std::sync::atomic::Ordering::Relaxed);
    let mut h = harness(app);
    h.run();
    assert!(!up());
    let socket = nutflix_manager::node::socket(&dir);
    let node = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    h.run();
    assert!(up());
    h.get_by_label_contains("Your node is up");
    assert!(h.query_by_label("Start my node").is_none());

    // Where no other window could open, this one stays and says so, for as long as it is so.
    let mut app = App::detached(Target::Own(dir.clone()), Hardened::default());
    app.again = None;
    let mut h = harness(app);
    h.get_by_label_contains("Close this window and open another to see it");
    let looks_again = h.output().viewport_output[&egui::ViewportId::ROOT].repaint_delay;
    assert!(looks_again.as_secs() < 1, "{looks_again:?}");
    drop(node);
    h.run();
    h.get_by_label("Start my node");

    let inside = Hardened {
        sandbox: nutflix_manager::sandbox::Sandbox::On {
            landlock: 6,
            calls: true,
            x11: false,
        },
        ..Hardened::default()
    };
    let mut h = harness(App::detached(Target::Own(dir.clone()), inside));
    h.get_by_label("connecting");
    let how = "To start your node, close this window and open it again.";
    assert!(h.query_by_label(how).is_none(), "nothing is known yet");
    h.state_mut().state.reduce(Msg::Down("gone".into()));
    h.run();
    h.get_by_label(how);
    assert!(h.query_by_label("Start my node").is_none());
    h.get_by_label_contains("sandboxed: it cannot read or change your files");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_creator_s_videos_are_ticked_and_asked_for_one_at_a_time() {
    let (mut h, mut fake) = looked_up(Fake::new());
    // In place of the library, newest first, with what the library holds already.
    assert!(h.query_by_label("Big Buck Bunny").is_none());
    h.get_by_label("Videos of");
    h.get_by_label("2026-12-20 · harbour-cranes");
    h.get_by_label("2026-11-25 · salt-flats · in your library");
    // Nothing is ticked, so there is nothing to add; and what is held cannot be ticked.
    click(&mut h, "Download and seed (0)");
    click(&mut h, "Salt Flats at Dusk");
    h.get_by_label("Download and seed (0)");
    assert_eq!(h.state_mut().take_sent(), []);
    let order = ["harbour-cranes", "night-market", "first-snow"];
    let all = order.map(|id| published(&h, id));
    // Ticked in any order, asked for in the order shown.
    for title in ["First Snow", "Night Market, One Take", "Harbour Cranes"] {
        click(&mut h, title);
    }
    click(&mut h, "Download and seed (3)");
    h.get_by_label(
        "Asking the node for “harbour-cranes”: it looks for a seeder for up to a minute. Still to ask for: 2, one at a time while this window is open.",
    );
    h.get_by_label("2026-12-20 · harbour-cranes · asking the node…");
    h.get_by_label("2026-12-10 · night-market · waiting");
    // One at a time: the next goes out once the one before it was answered.
    for a in &all {
        let asked = serve(&mut h, &mut fake);
        assert_eq!(asked, Call::Add(VideoRef { a: a.clone() }));
    }
    assert_eq!(h.state_mut().take_sent(), []);
    assert!(h.query_by_label_contains("Asking the node").is_none());
    assert_eq!(h.get_all_by_label_contains("in your library").count(), 4);
    h.get_by_label("Download and seed (0)");
    // Closed, the library is back, with them in it, and the npub is out of the field.
    click(&mut h, "Close");
    assert!(h.state().add.is_empty());
    feed(h.state_mut(), &mut fake, Call::List(List::default()));
    h.run();
    h.get_by_label("Big Buck Bunny");
    h.get_by_label("Harbour Cranes");
}

#[test]
fn a_video_that_was_not_added_says_why_and_the_rest_go_on_or_are_stopped() {
    let (mut h, _) = looked_up(Fake::new());
    for title in ["Harbour Cranes", "Night Market, One Take", "First Snow"] {
        click(&mut h, title);
    }
    click(&mut h, "Download and seed (3)");
    let sent = h.state_mut().take_sent();
    refuse(&mut h, sent[0].clone(), ErrorCode::Unavailable);
    // With the video it is about, and at the foot of the window.
    h.get_by_label("no relay or seeder answered in time");
    h.get_by_label("Adding “harbour-cranes” failed: no relay or seeder answered in time");
    let second = VideoRef {
        a: published(&h, "night-market"),
    };
    assert_eq!(h.state_mut().take_sent(), [Call::Add(second.clone())]);
    click(&mut h, "Stop the rest");
    refuse(&mut h, Call::Add(second), ErrorCode::OverCap);
    assert_eq!(h.state_mut().take_sent(), []);
    assert!(h.query_by_label_contains("Still to ask for").is_none());
    // Any of them can be ticked again.
    click(&mut h, "Harbour Cranes");
    click(&mut h, "Download and seed (1)");
    assert_eq!(h.state_mut().take_sent(), [sent[0].clone()]);
    assert!(
        h.query_by_label("no relay or seeder answered in time")
            .is_none()
    );
}

#[test]
fn the_rest_wait_for_the_node_to_come_back_and_go_out_while_the_window_is_hidden() {
    let (mut h, _) = looked_up(Fake::new());
    for title in ["Harbour Cranes", "Night Market, One Take"] {
        click(&mut h, title);
    }
    click(&mut h, "Download and seed (2)");
    let first = h.state_mut().take_sent().remove(0);
    let hello = h.state().state.hello.clone().unwrap();
    let app = h.state_mut();
    app.state.reduce(Msg::Unknown(first));
    app.state.reduce(Msg::Down("gone".into()));
    app.step();
    assert_eq!(app.take_sent(), []);
    assert_eq!(app.queue.len(), 1);
    app.state.reduce(Msg::Up(hello));
    app.step();
    assert_eq!(app.take_sent().len(), 1);
    assert!(app.queue.is_empty());
}

#[test]
fn an_address_goes_before_the_videos_still_waiting_and_never_twice() {
    let (mut h, _) = looked_up(Fake::new());
    for title in ["Harbour Cranes", "Night Market, One Take"] {
        click(&mut h, title);
    }
    click(&mut h, "Download and seed (2)");
    let first = h.state_mut().take_sent();
    let last = published(&h, "first-snow");
    // The one being asked for, one that waits, and one that is new.
    for a in [
        published(&h, "harbour-cranes"),
        published(&h, "night-market"),
        last.clone(),
    ] {
        h.state_mut().add = a;
        h.run();
        click(&mut h, "Download and seed");
    }
    assert_eq!(h.state_mut().take_sent(), []);
    assert_eq!(h.state().queue, [last, published(&h, "night-market")]);
    assert_eq!(first.len(), 1);
}

#[test]
fn more_of_a_creator_is_read_a_page_at_a_time() {
    let (mut h, mut fake) = looked_up(Fake::new().paging(3));
    assert!(h.query_by_label("First Snow").is_none());
    let c = h.state().state.creator.clone().unwrap();
    click(&mut h, "Show more");
    let asked = Lookup {
        npub: c.npub,
        namespace: c.namespace,
        cursor: c.next,
    };
    assert_eq!(serve(&mut h, &mut fake), Call::Lookup(asked));
    h.get_by_label("First Snow");
    assert!(h.query_by_label("Show more").is_none());
}

#[test]
fn what_a_creator_calls_a_video_is_cleaned_and_a_cut_reading_is_said() {
    let (mut h, fake) = looked_up(Fake::new());
    let creator = nutflix_manager::npub::key(fake.creator()).unwrap();
    let a = |id: &str| format!("38504:{creator}:nfx:testnet:1:{id}");
    let video = |id: &str, title: &str| Found {
        a: a(id),
        title: title.into(),
        published_at: u64::MAX,
        held: false,
    };
    let page = LookupOk {
        videos: vec![
            video("one", "Holiday\u{202e}gpj.exe \u{200b}\u{7}"),
            // Two that look the same are two all the same.
            video("two", "Holidaygpj.exe"),
        ],
        next: None,
        incomplete: true,
    };
    h.state_mut().state.creator = None;
    h.state_mut().state.reduce(Msg::Answer {
        call: Call::Lookup(Lookup {
            npub: fake.creator().to_owned(),
            namespace: "nfx:testnet:1".into(),
            cursor: None,
        }),
        result: Ok(serde_json::to_value(page).unwrap()),
        polled: false,
    });
    h.run();
    h.get_by_label("on nfx:testnet:1");
    h.get_by_label("The creator may have more videos than the node read.");
    assert_eq!(h.get_all_by_label("Holidaygpj.exe").count(), 2);
    click(&mut h, "Holidaygpj.exe");
    click(&mut h, "Download and seed (1)");
    let sent = h.state_mut().take_sent();
    assert_eq!(sent, [Call::Add(VideoRef { a: a("two") })]);
}

#[test]
fn what_may_be_a_secret_key_is_neither_looked_up_nor_kept() {
    let (app, fake) = connected(Fake::new(), Tab::Library);
    let npub = fake.creator().to_owned();
    let mut h = harness(app);
    for secret in [format!("nostr:nsec1{}", "q".repeat(58)), "0f".repeat(32)] {
        h.state_mut().add = secret;
        h.run();
        click(&mut h, "Download and seed");
        assert_eq!(h.state_mut().take_sent(), []);
        assert!(h.state().add.is_empty());
        let said = &h.state().state.notices.back().unwrap().text;
        assert!(said.contains("not sent") && !said.contains("0f0f"));
    }
    // In the field beside it, too.
    for secret in [format!("nsec1{}", "q".repeat(58)), "0f".repeat(32)] {
        h.state_mut().add = npub.clone();
        h.state_mut().network = Some(secret);
        h.run();
        click(&mut h, "Look up");
        assert_eq!(h.state_mut().take_sent(), []);
        assert_eq!(h.state().network, None);
        // Nor does it stay there unseen once the npub is gone.
        h.state_mut().network = Some("0f".repeat(32));
        h.state_mut().add.clear();
        h.run();
        assert_eq!(h.state().network, None);
    }
    // A network's name does.
    h.state_mut().network = Some("nfx:testnet:2".into());
    h.run();
    assert_eq!(h.state().network.as_deref(), Some("nfx:testnet:2"));
    // What is neither an address nor an npub stays, to be put right.
    h.state_mut().add = npub[..60].to_owned();
    h.run();
    click(&mut h, "Download and seed");
    assert_eq!(h.state_mut().take_sent(), []);
    assert_eq!(h.state().add, npub[..60]);
    h.get_by_label("That npub is cut short or mistyped: copy it again.");
}

#[test]
fn a_node_that_cannot_look_up_or_publish_is_asked_for_neither() {
    let fake = Fake::new()
        .without(proto::cap::LOOKUP)
        .without(proto::cap::PUBLISH);
    let (app, fake) = connected(fake, Tab::Library);
    let mut h = harness(app);
    h.state_mut().add = fake.creator().to_owned();
    h.run();
    h.get_by_label("This node cannot look up a creator.");
    click(&mut h, "Look up");
    h.state_mut().tab = Tab::Publish;
    h.run();
    h.get_by_label("This node does not publish from the window.");
    assert!(h.query_by_label("Publish…").is_none());
    assert_eq!(h.state_mut().take_sent(), []);
}

/// A window on the Publish tab over a node with one creator key, its form filled.
fn ready_to_publish() -> (Harness<'static, App>, Fake, String) {
    let (app, mut fake) = connected(Fake::new(), Tab::Publish);
    let mut h = harness(app);
    // Asked for once, when the tab is opened.
    assert_eq!(serve(&mut h, &mut fake), Call::Keys);
    h.get_by_label("The node has none yet.");
    // A key is made only once that was confirmed, and is then the one picked.
    click(&mut h, "New key…");
    h.get_by_label("Make a creator key?");
    click(&mut h, "Cancel");
    assert_eq!(h.state_mut().take_sent(), []);
    click(&mut h, "New key…");
    click(&mut h, "Make key");
    assert!(h.query_by_label("Make a creator key?").is_none());
    assert_eq!(serve(&mut h, &mut fake), Call::KeyCreate);
    let npub = h.state().publish.key.clone().expect("the key just made");
    h.get_by_value(&short_npub(&npub));
    let form = &mut h.state_mut().publish;
    form.package = "/srv/bunny.pkg".into();
    form.title = "A title".into();
    form.description = "About it.".into();
    form.tags = "#Animation, boats".into();
    h.run();
    (h, fake, npub)
}

#[test]
fn publishing_asks_first_and_then_says_where_it_went() {
    let (mut h, mut fake, npub) = ready_to_publish();
    click(&mut h, "Publish…");
    h.get_by_label("Publish this video?");
    h.get_by_label_contains("the node's IP address is public");
    // All that goes out, and from where.
    h.get_by_label("Folder: /srv/bunny.pkg");
    h.get_by_label("Description (9 characters): About it.");
    h.get_by_label("Tags: animation, boats");
    click(&mut h, "Cancel");
    assert_eq!(h.state_mut().take_sent(), []);
    click(&mut h, "Publish…");
    click(&mut h, "Publish");
    assert!(h.query_by_label("Publish this video?").is_none());
    let sent = h.state_mut().take_sent();
    let [Call::Publish(p)] = sent.as_slice() else {
        panic!("{sent:?}");
    };
    let asked = Publish {
        attempt: p.attempt.clone(),
        package: "/srv/bunny.pkg".into(),
        key: npub.clone(),
        title: "A title".into(),
        description: Some("About it.".into()),
        alt: None,
        tags: vec!["animation".into(), "boats".into()],
    };
    assert_eq!(*p, asked);
    // While the node is at it nothing more is sent, and stopping the node says what it cuts.
    h.get_by_label("Publishing “A title”…");
    click(&mut h, "Publish…");
    assert!(h.query_by_label("Publish this video?").is_none());
    h.state_mut().tab = Tab::Overview;
    h.run();
    click(&mut h, "Stop node…");
    h.get_by_label_contains("It is publishing “A title”. Stopping the node cuts that off");
    click(&mut h, "Cancel");
    h.state_mut().tab = Tab::Publish;
    h.run();
    assert_eq!(h.state_mut().take_sent(), []);
    // Out: the address to copy, and the form ready for the next, under the same key.
    feed(h.state_mut(), &mut fake, Call::Publish(asked));
    h.run();
    h.get_by_label("Published “published”: 1 relay took it.");
    h.get_by_label("Copy address");
    let form = &h.state().publish;
    assert_eq!(form.key.as_deref(), Some(npub.as_str()));
    for field in [&form.package, &form.title, &form.description, &form.tags] {
        assert!(field.is_empty(), "{field}");
    }
}

#[test]
fn a_publish_that_failed_leaves_the_form_to_be_put_right() {
    let (mut h, _, _) = ready_to_publish();
    click(&mut h, "Publish…");
    click(&mut h, "Publish");
    let first = h.state_mut().take_sent().remove(0);
    refuse(&mut h, first.clone(), ErrorCode::Unavailable);
    h.get_by_label("Publishing failed: no relay said that it took it (one may have it all the same), or the node was stopping.");
    assert_eq!(h.state().publish.package, "/srv/bunny.pkg");
    assert_eq!(h.state().publish.title, "A title");
    // Sent again it is another publish, and what the last came to is no longer shown.
    click(&mut h, "Publish…");
    click(&mut h, "Publish");
    let second = h.state_mut().take_sent().remove(0);
    let (Call::Publish(first), Call::Publish(second)) = (first, second) else {
        panic!("not two publishes");
    };
    assert_ne!(first.attempt, second.attempt);
    assert!(h.query_by_label_contains("Publishing failed").is_none());
    // One the node holds no outcome of: said, and never taken for done.
    h.state_mut()
        .state
        .reduce(Msg::Unknown(Call::Publish(second)));
    h.run();
    h.get_by_label_contains("Whether it was published is not known.");
    assert_eq!(h.state().publish.title, "A title");
}

#[test]
fn a_form_that_is_not_right_is_not_asked_about() {
    let (mut h, _, _) = ready_to_publish();
    h.state_mut().publish.package = "bunny.pkg".into();
    h.run();
    click(&mut h, "Publish…");
    h.get_by_label_contains("Not sent: give the package's folder by its whole path");
    assert!(h.query_by_label("Publish this video?").is_none());
    // A secret key goes out of the field it was typed into, and no word of it is said.
    let nsec = format!("nsec1{}", "q".repeat(58));
    h.state_mut().publish.package = "/srv/bunny.pkg".into();
    h.state_mut().publish.description = nsec.clone();
    h.run();
    click(&mut h, "Publish…");
    h.get_by_label_contains("Not sent: that was a secret key (nsec)");
    assert!(h.query_by_label_contains(&nsec[..12]).is_none());
    assert!(h.state().publish.description.is_empty());
    assert_eq!(h.state().publish.title, "A title");
    assert!(h.query_by_label("Publish this video?").is_none());
    assert_eq!(h.state_mut().take_sent(), []);
    // A text that names what a secret key begins with is not one: it stays, to be reworded.
    let about = "Never show anyone your nsec1… key.";
    h.state_mut().publish.description = about.into();
    h.run();
    click(&mut h, "Publish…");
    h.get_by_label_contains("and the description has that in it");
    assert_eq!(h.state().publish.description, about);
    assert!(h.query_by_label("Publish this video?").is_none());
    assert_eq!(h.state_mut().take_sent(), []);
    h.state_mut().publish.description.clear();
    h.run();
    // Put right, it is.
    click(&mut h, "Publish…");
    h.get_by_label("Publish this video?");
    assert!(h.query_by_label_contains("Not sent").is_none());
}

#[test]
fn a_key_is_picked_from_those_the_node_holds() {
    let (mut h, mut fake, first) = ready_to_publish();
    fake.answer(&Call::KeyCreate).unwrap();
    feed(h.state_mut(), &mut fake, Call::Keys);
    h.run();
    // The one picked stays picked.
    assert_eq!(h.state().publish.key.as_deref(), Some(first.as_str()));
    let second = h.state().state.keys.as_ref().unwrap()[1].clone();
    click(&mut h, "Creator key");
    click(&mut h, &short_npub(&second));
    assert_eq!(h.state().publish.key.as_deref(), Some(second.as_str()));
    // The node came back with other keys, two of them: none of those is picked for the user.
    let mut other = Fake::new();
    for _ in 0..2 {
        other.answer(&Call::KeyCreate).unwrap();
    }
    let hello = h.state().state.hello.clone().unwrap();
    h.state_mut().state.reduce(Msg::Down("gone".into()));
    h.state_mut().state.reduce(Msg::Up(hello));
    h.run();
    h.get_by_label("Reading the node's creator keys…");
    assert_eq!(serve(&mut h, &mut other), Call::Keys);
    assert_eq!(h.state().publish.key, None);
    h.get_by_value("pick one");
    click(&mut h, "Publish…");
    h.get_by_label("Not sent: pick a creator key, or make one");
}

#[test]
fn keys_the_node_refused_to_give_are_asked_for_again_by_hand() {
    let (app, mut fake) = connected(Fake::new(), Tab::Publish);
    let mut h = harness(app);
    let asked = h.state_mut().take_sent().remove(0);
    refuse(&mut h, asked, ErrorCode::Internal);
    h.get_by_label_contains("The node did not give its creator keys");
    // Not every frame.
    assert_eq!(h.state_mut().take_sent(), []);
    click(&mut h, "Ask again");
    assert_eq!(serve(&mut h, &mut fake), Call::Keys);
    h.get_by_label("The node has none yet.");
}

#[test]
fn with_seeding_off_nothing_is_offered_that_needs_it() {
    let (mut h, mut fake) = looked_up(Fake::new());
    let off = SettingsPatch {
        seeding: Some(false),
        ..Default::default()
    };
    fake.answer(&Call::SettingsSet(SettingsSet { settings: off }))
        .unwrap();
    feed(h.state_mut(), &mut fake, Call::Status);
    h.run();
    h.get_by_label("Seeding is off: turn it on in Options to add videos.");
    click(&mut h, "Harbour Cranes");
    h.get_by_label("Download and seed (0)");
    // Nor for an address, nor to go on with a paused video.
    let typed = published(&h, "harbour-cranes");
    click(&mut h, "Close");
    h.state_mut().add = typed.clone();
    let paused = h.state().state.rows[1].a.clone();
    let of = |a: &String| VideoRef { a: a.clone() };
    fake.answer(&Call::Pause(of(&paused))).unwrap();
    feed(h.state_mut(), &mut fake, Call::List(List::default()));
    h.run();
    h.get_by_label("Seeding is off: turn it on in Options to add videos.");
    click(&mut h, "Download and seed");
    click(&mut h, "Resume");
    assert_eq!(h.state_mut().take_sent(), []);
    assert_eq!(h.state().add, typed);
    assert!(h.state().queue.is_empty());
    h.state_mut().tab = Tab::Publish;
    h.run();
    assert_eq!(serve(&mut h, &mut fake), Call::Keys);
    h.get_by_label("Seeding is off: turn it on in Options to publish.");
    click(&mut h, "Publish…");
    assert!(h.query_by_label_contains("Not sent").is_none());
    assert_eq!(h.state_mut().take_sent(), []);
}

/// What the field `name` holds.
fn holds(h: &Harness<'static, App>, name: &str) -> String {
    h.get_by_label(name).value().unwrap_or_default()
}

/// Type `typed` into the field `name`, and leave it there long enough for undo to know it.
fn type_into(h: &mut Harness<'static, App>, name: &str, typed: &str) {
    h.get_by_label(name).focus();
    h.step();
    h.get_by_label(name).type_text(typed);
    h.run_steps(8);
}

/// Press Ctrl and `key` in the field `name`.
fn control(h: &mut Harness<'static, App>, name: &str, key: Key) {
    h.get_by_label(name).focus();
    h.step();
    h.key_press_modifiers(Modifiers::COMMAND, key);
    h.run_steps(2);
}

/// Take out all the field `name` holds, by hand.
fn wipe(h: &mut Harness<'static, App>, name: &str) {
    control(h, name, Key::A);
    h.key_press(Key::Backspace);
    h.run_steps(2);
    assert_eq!(holds(h, name), "");
}

#[test]
fn undo_brings_no_secret_key_back() {
    let (app, _) = connected(Fake::new(), Tab::Library);
    let mut h = harness(app);
    // Undo works in this harness: what is no key comes back.
    type_into(&mut h, "Add", "bunny");
    wipe(&mut h, "Add");
    control(&mut h, "Add", Key::Z);
    assert_eq!(holds(&h, "Add"), "bunny");

    let nsec = format!("nsec1{}", "q".repeat(58));
    for (tab, field, button) in [
        (Tab::Library, "Add", "Download and seed"),
        (Tab::Publish, "Package folder", "Publish…"),
        (Tab::Publish, "Title", "Publish…"),
        (Tab::Publish, "Description", "Publish…"),
        (Tab::Publish, "Tags", "Publish…"),
        (
            Tab::Options,
            "Relays (wss://, one a line)",
            "Save and restart node",
        ),
        (
            Tab::Options,
            "iroh relays (one a line)",
            "Save and restart node",
        ),
        (Tab::Options, "Storage cap (GiB)", "Save and restart node"),
    ] {
        let (mut app, mut fake) = connected(Fake::new(), tab);
        feed(&mut app, &mut fake, Call::Keys);
        let mut h = harness(app);
        let before = holds(&h, field);
        // Refused, and out of the field: what the node has is back in it.
        type_into(&mut h, field, &nsec);
        assert_eq!(holds(&h, field), format!("{before}{nsec}"), "{field}");
        click(&mut h, button);
        assert_eq!(holds(&h, field), before, "{field}");
        control(&mut h, field, Key::Z);
        assert_eq!(holds(&h, field), before, "{field}");
        assert_eq!(h.state_mut().take_sent(), [], "{field}");
        // Deleted by hand, all at once.
        type_into(&mut h, field, &nsec);
        wipe(&mut h, field);
        control(&mut h, field, Key::Z);
        assert_eq!(holds(&h, field), "", "{field}");
        // Or its beginning first: what is left is no key any more, and most of one.
        type_into(&mut h, field, &nsec);
        // The start of the text, not of the line: a field may wrap it.
        h.key_press_modifiers(Modifiers::CTRL | Modifiers::COMMAND, Key::Home);
        for _ in 0..5 {
            h.key_press(Key::Delete);
        }
        h.run_steps(8);
        assert_eq!(holds(&h, field), nsec[5..], "{field}");
        wipe(&mut h, field);
        control(&mut h, field, Key::Z);
        assert_eq!(holds(&h, field), "", "{field}");
        // And undo works again once nothing of it is left.
        type_into(&mut h, field, "bunny");
        wipe(&mut h, field);
        control(&mut h, field, Key::Z);
        assert_eq!(holds(&h, field), "bunny", "{field}");
    }

    // Pasted and taken back at once, before a frame has shown it: redo has it then.
    let (app, _) = connected(Fake::new(), Tab::Library);
    let mut h = harness(app);
    h.get_by_label("Add").focus();
    h.run_steps(2);
    let undo = egui::Event::Key {
        key: Key::Z,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::COMMAND,
    };
    let events = [egui::Event::Paste(nsec), undo];
    h.input_mut().events.extend(events);
    h.step();
    assert_eq!(holds(&h, "Add"), "");
    control(&mut h, "Add", Key::Y);
    assert_eq!(holds(&h, "Add"), "");

    // A key in hex, where one could be meant.
    let (app, fake) = connected(Fake::new(), Tab::Library);
    let mut h = harness(app);
    type_into(&mut h, "Add", &"0f".repeat(32));
    click(&mut h, "Download and seed");
    control(&mut h, "Add", Key::Z);
    assert_eq!(holds(&h, "Add"), "");
    h.state_mut().add = fake.creator().to_owned();
    h.run();
    wipe(&mut h, "Network");
    type_into(&mut h, "Network", &"0f".repeat(32));
    click(&mut h, "Look up");
    control(&mut h, "Network", Key::Z);
    assert!(!holds(&h, "Network").contains("0f0f"));
    assert_eq!(h.state_mut().take_sent(), []);
}

#[test]
fn what_may_be_a_key_in_hex_is_pointed_out_before_it_is_public() {
    let (mut h, _, _) = ready_to_publish();
    let warned = |h: &Harness<'static, App>| {
        h.get_by_label("Publish this video?");
        h.query_by_label_contains("64 hex digits in a row")
            .is_some()
    };
    click(&mut h, "Publish…");
    assert!(!warned(&h));
    click(&mut h, "Cancel");
    let hex = "0F".repeat(32);
    for (title, description, tags) in [
        (hex.as_str(), "", ""),
        ("A title", hex.as_str(), ""),
        ("A title", "", hex.as_str()),
    ] {
        let form = &mut h.state_mut().publish;
        form.title = title.into();
        form.description = description.into();
        form.tags = tags.into();
        h.run();
        click(&mut h, "Publish…");
        assert!(warned(&h), "{title:?} {description:?} {tags:?}");
        click(&mut h, "Cancel");
    }
    assert_eq!(h.state_mut().take_sent(), []);
}

#[test]
fn a_node_without_a_key_says_so_in_place_of_its_library() {
    let (app, _) = connected(Fake::new().keyless(), Tab::Library);
    let mut h = harness(app);
    h.get_by_label("This node was started without a key (--key), so it keeps no library.");
    assert!(h.query_by_label("Download and seed").is_none());
    assert!(h.query_by_label("Nothing here yet.").is_none());
    h.state_mut().tab = Tab::Publish;
    h.run();
    h.get_by_label("This node was started without a key (--key), so it publishes nothing.");
    // Its options are there.
    h.state_mut().tab = Tab::Options;
    h.run();
    h.get_by_label("Save and restart node");
    assert_eq!(h.state_mut().take_sent(), []);
}

#[test]
fn seeding_off_is_not_said_of_videos_a_command_line_names() {
    let (mut app, _) = connected(Fake::new(), Tab::Overview);
    app.state.status.as_mut().unwrap().seeding_on = false;
    let mut h = harness(app);
    let either_way = "are seeded (--seed, --fetch) or served (--pull) either way.";
    // A node this window started names none.
    h.get_by_label("off");
    h.state_mut().tab = Tab::Options;
    h.run();
    assert!(h.query_by_label_contains(either_way).is_none());
    // Of any other the socket does not say.
    h.state_mut().target = Target::Service("/run/user/1000/nutflixd/control.sock".into());
    h.run();
    h.get_by_label_contains(either_way);
    h.state_mut().tab = Tab::Overview;
    h.run();
    h.get_by_label("off, but for videos named with --seed or --fetch");
}

/// A window with two videos to add: the first asked for, the second still to be.
fn two_to_add() -> (Harness<'static, App>, Fake, Call) {
    let (mut h, fake) = looked_up(Fake::new());
    for title in ["Harbour Cranes", "Night Market, One Take"] {
        click(&mut h, title);
    }
    click(&mut h, "Download and seed (2)");
    let first = h.state_mut().take_sent().remove(0);
    (h, fake, first)
}

#[test]
fn the_rest_wait_while_the_node_would_refuse_each_of_them_at_once() {
    let (mut h, mut fake, first) = two_to_add();
    let status = |h: &mut Harness<'static, App>, change: &dyn Fn(&mut StatusOk)| {
        let mut said = h.state().state.status.unwrap();
        change(&mut said);
        h.state_mut().state.reduce(Msg::Answer {
            call: Call::Status,
            result: Ok(serde_json::to_value(said).unwrap()),
            polled: true,
        });
        h.run();
    };
    // Every relay is gone before the first is answered: that one is refused, no other is.
    status(&mut h, &|s| s.relays_connected = 0);
    refuse(&mut h, first, ErrorCode::Unavailable);
    assert_eq!(h.state_mut().take_sent(), []);
    h.get_by_label(
        "Still to ask for: 1. None of the node's relays is connected: this goes on once one is.",
    );
    // An address typed meanwhile waits with them, first in line.
    let typed = published(&h, "first-snow");
    h.state_mut().add = typed.clone();
    h.run();
    click(&mut h, "Download and seed");
    assert_eq!(h.state_mut().take_sent(), []);
    assert_eq!(h.state().queue.front(), Some(&typed));
    // Seeding turned off keeps them back as well.
    status(&mut h, &|s| (s.relays_connected, s.seeding_on) = (1, false));
    assert_eq!(h.state_mut().take_sent(), []);
    h.get_by_label("Still to ask for: 2. Seeding is off: this goes on once it is on.");
    status(&mut h, &|s| s.seeding_on = true);
    let of = |a: &str| Call::Add(VideoRef { a: a.to_owned() });
    assert_eq!(serve(&mut h, &mut fake), of(&typed));
    let last = published(&h, "night-market");
    assert_eq!(serve(&mut h, &mut fake), of(&last));
}

#[test]
fn a_node_told_to_stop_is_asked_for_nothing_more_and_the_window_says_to_wait() {
    let (mut h, mut fake, first) = two_to_add();
    h.state_mut().tab = Tab::Overview;
    h.run();
    click(&mut h, "Stop node…");
    click(&mut h, "Stop node");
    // The node is at the first still: the request to stop waits behind it, in this window.
    assert_eq!(h.state_mut().take_sent(), [Call::Shutdown]);
    h.get_by_label_contains("Stopping the node. Keep this window open until it has");
    assert!(h.query_by_label("Stop node…").is_none());
    feed(h.state_mut(), &mut fake, first);
    h.run();
    assert_eq!(h.state_mut().take_sent(), []);
    feed(h.state_mut(), &mut fake, Call::Shutdown);
    h.state_mut().tab = Tab::Library;
    h.run();
    h.get_by_label(
        "Still to ask for: 1. The node is stopping: this goes on once a node answers here again.",
    );
    assert_eq!(h.state_mut().take_sent(), []);
    // Stopped, and started again.
    let hello = h.state().state.hello.clone().unwrap();
    h.state_mut().state.reduce(Msg::Down("gone".into()));
    h.run();
    h.state_mut().state.reduce(Msg::Up(hello));
    h.run();
    let last = published(&h, "night-market");
    assert_eq!(serve(&mut h, &mut fake), Call::Add(VideoRef { a: last }));
}

#[test]
fn a_video_that_never_went_out_is_asked_for_first_once_there_is_a_node() {
    let (mut h, _, first) = two_to_add();
    let hello = h.state().state.hello.clone().unwrap();
    let app = h.state_mut();
    app.state.reduce(Msg::Down("gone".into()));
    app.state.reduce(Msg::Unsent(first.clone()));
    app.step();
    assert_eq!(app.take_sent(), []);
    assert_eq!(app.queue.len(), 2);
    app.state.reduce(Msg::Up(hello));
    app.step();
    assert_eq!(app.take_sent(), [first]);
    assert_eq!(app.queue.len(), 1);
}

#[test]
fn what_was_meant_for_one_node_never_goes_to_another() {
    let (mut h, _, _) = two_to_add();
    click(&mut h, "First Snow");
    let app = h.state_mut();
    let a = app.state.rows[0].a.clone();
    app.confirm = Some(Confirm {
        a,
        title: "Big Buck Bunny".into(),
        published: false,
        held: 1,
        delete_files: true,
    });
    app.confirm_stop = true;
    app.publish.confirm_key = true;
    app.form.relays = "wss://typed.example".into();
    let same = app.state.hello.clone().unwrap();
    // The same node, back: all of it stands.
    app.state.reduce(Msg::Down("gone".into()));
    app.state.reduce(Msg::Up(same.clone()));
    h.run();
    assert!(h.state().confirm.is_some() && h.state().confirm_stop);
    h.get_by_label("Videos of");
    h.state_mut().take_sent();
    h.state_mut().queue.push_back("38504:one more".into());
    // Another one, at the same socket.
    let mut other = same;
    other.node = Some("0f".repeat(32));
    let app = h.state_mut();
    app.state.reduce(Msg::Down("gone".into()));
    app.state.reduce(Msg::Up(other));
    h.run();
    let app = h.state_mut();
    assert_eq!(app.take_sent(), []);
    assert!(app.queue.is_empty() && app.picked.is_empty());
    assert!(app.confirm.is_none() && !app.confirm_stop && !app.publish.confirm_key);
    assert_eq!(app.form.relays, "");
    assert!(h.query_by_label("Videos of").is_none());
    h.get_by_label(
        "Another node answers here now: 1 video still to be added to the one before it will not be asked for",
    );
}

#[test]
fn the_question_whether_to_stop_one_node_never_stops_another() {
    let key = |byte: &str| Some(byte.repeat(32));
    // A node that gives no key may be any, each time one answers.
    for (asked, next, stands) in [
        (key("0f"), key("0f"), true),
        (key("0f"), key("ab"), false),
        (key("0f"), None, false),
        (None, key("0f"), false),
        (None, None, false),
    ] {
        let case = format!("{asked:?} then {next:?}");
        let (mut app, _) = connected(Fake::new(), Tab::Overview);
        let up = |app: &mut App, node: &Option<String>| {
            let mut hello = app.state.hello.clone().unwrap();
            hello.node.clone_from(node);
            app.state.reduce(Msg::Down("gone".into()));
            app.state.reduce(Msg::Up(hello));
        };
        up(&mut app, &asked);
        let mut h = harness(app);
        h.run();
        click(&mut h, "Stop node…");
        h.get_by_label("Stop the node?");
        up(h.state_mut(), &next);
        h.run();
        let open = h.query_by_label("Stop the node?").is_some();
        assert_eq!((open, h.state().confirm_stop), (stands, stands), "{case}");
        if stands {
            click(&mut h, "Stop node");
        }
        let sent = h.state_mut().take_sent();
        assert_eq!(sent.contains(&Call::Shutdown), stands, "{case}: {sent:?}");
    }
}

#[test]
fn how_a_publish_stands_is_said_as_far_as_the_window_knows() {
    let (mut h, mut fake, _) = ready_to_publish();
    click(&mut h, "Publish…");
    click(&mut h, "Publish");
    let sent = h.state_mut().take_sent();
    let [Call::Publish(p)] = sent.as_slice() else {
        panic!("{sent:?}");
    };
    let hello = h.state().state.hello.clone().unwrap();
    // It may still wait in this window behind another request: closing it would lose it.
    let keep = "Keep this window open until the node has it";
    let close = "You can close this window meanwhile";
    h.get_by_label_contains(keep);
    assert!(h.query_by_label_contains(close).is_none());
    // Once the node says it is at it, and at no other, the window may be closed.
    let running = |h: &mut Harness<'static, App>, attempt: &str| {
        h.state_mut().state.reduce(Msg::Running(attempt.to_owned()));
        h.run();
    };
    running(&mut h, &"0".repeat(proto::ATTEMPT_HEX));
    h.get_by_label_contains(keep);
    running(&mut h, &p.attempt);
    h.get_by_label_contains(close);
    assert!(h.query_by_label_contains(keep).is_none());
    // Not connected: the node may be at it or gone.
    h.state_mut().state.reduce(Msg::Down("gone".into()));
    h.run();
    h.get_by_label_contains("This window is not connected to the node");
    assert!(h.query_by_label_contains(close).is_none());
    // Stopped from here.
    h.state_mut().state.reduce(Msg::Up(hello));
    running(&mut h, &p.attempt);
    feed(h.state_mut(), &mut fake, Call::Shutdown);
    h.state_mut().state.reduce(Msg::Down("gone".into()));
    h.run();
    h.get_by_label_contains("The node was told to stop");
    h.get_by_label("Publishing “A title”…");
}

#[test]
fn a_publish_left_at_another_node_does_not_hold_the_form() {
    let (mut h, mut fake, _) = ready_to_publish();
    click(&mut h, "Publish…");
    click(&mut h, "Publish");
    let sent = h.state_mut().take_sent().remove(0);
    let one = h.state().state.hello.clone().unwrap();
    let other = HelloOk {
        node: Some("ab".repeat(32)),
        ..one.clone()
    };
    h.state_mut().state.reduce(Msg::Up(other));
    h.run();
    h.get_by_label_contains("than the one that was to publish “A title”.");
    h.get_by_label_contains("This window asks how it went once that one answers here again.");
    assert!(h.query_by_label("Publishing “A title”…").is_none());
    // The form is this node's now, with its keys.
    assert_eq!(serve(&mut h, &mut fake), Call::Keys);
    click(&mut h, "Publish…");
    h.get_by_label("Publish this video?");
    click(&mut h, "Cancel");
    // The first again: how it went, and what the form holds since is left alone.
    h.state_mut().state.reduce(Msg::Up(one));
    feed(h.state_mut(), &mut fake, sent);
    h.run();
    h.get_by_label("Published “published”: 1 relay took it.");
    assert_eq!(h.state().publish.title, "A title");
}

#[test]
fn a_key_picked_while_another_is_made_stays_picked() {
    let (mut h, mut fake, first) = ready_to_publish();
    fake.answer(&Call::KeyCreate).unwrap();
    feed(h.state_mut(), &mut fake, Call::Keys);
    h.run();
    let second = h.state().state.keys.as_ref().unwrap()[1].clone();
    click(&mut h, "New key…");
    click(&mut h, "Make key");
    click(&mut h, "Creator key");
    click(&mut h, &short_npub(&second));
    assert_eq!(serve(&mut h, &mut fake), Call::KeyCreate);
    assert_eq!(h.state().publish.key.as_deref(), Some(second.as_str()));
    assert_eq!(h.state().state.keys.as_ref().unwrap().len(), 3);
    // With nothing picked meanwhile, the new one is.
    click(&mut h, "New key…");
    click(&mut h, "Make key");
    assert_eq!(serve(&mut h, &mut fake), Call::KeyCreate);
    let picked = h.state().publish.key.clone().unwrap();
    assert!(picked != first && picked != second, "{picked}");
}

#[test]
fn the_last_question_shows_all_that_goes_out_and_its_buttons_stay_in_sight() {
    let (mut h, _, _) = ready_to_publish();
    let form = &mut h.state_mut().publish;
    form.title = "W ".repeat(100).trim_end().into();
    form.description = "w ".repeat(5000).trim_end().into();
    let tags: Vec<String> = (0..16)
        .map(|n| format!("{n:x}{}", "w".repeat(63)))
        .collect();
    form.tags = tags.join(",");
    h.run();
    let button = h.get_by_label("Publish…").rect();
    assert!(button.bottom() < 760.0, "{button:?}");
    click(&mut h, "Publish…");
    h.get_by_label(&form_title(&h));
    h.get_by_label_contains("Description (9999 characters): w w");
    h.get_by_label(&format!("Tags: {}", tags.join(", ")));
    let button = h.get_all_by_label("Publish").last().unwrap().rect();
    assert!(button.bottom() < 760.0, "{button:?}");
    click(&mut h, "Publish");
    assert_eq!(h.state_mut().take_sent().len(), 1);
}

/// The title in the Publish form, as typed.
fn form_title(h: &Harness<'static, App>) -> String {
    h.state().publish.title.clone()
}
