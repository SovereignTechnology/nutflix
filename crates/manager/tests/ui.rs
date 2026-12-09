//! The window, drawn headless (`egui_kittest`) over a node in memory: what it shows, and
//! exactly which requests a click sends. The harness panics on any character the Go fonts
//! cannot draw, so these also prove the window's own words fit its fonts.

use eframe::egui;
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable as _;
use nutflix_manager::app::{App, Tab, Target};
use nutflix_manager::fake::Fake;
use nutflix_manager::harden::Hardened;
use nutflix_manager::proto::{
    self, Call, Hello, List, Reason, Remove, SettingsPatch, SettingsSet, State, Video, VideoRef,
};
use nutflix_manager::worker::Msg;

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
    feed(&mut app, &mut fake, Call::Status);
    feed(&mut app, &mut fake, Call::List(List::default()));
    // As the worker does: settings only from a node that offers them.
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

    h.get_by_label("Start my node").click();
    h.run();
    h.get_by_label("give at least one relay");

    let nsec = format!("nsec1{}", "z".repeat(58));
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
