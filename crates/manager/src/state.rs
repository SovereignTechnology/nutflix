//! What the window knows about the node, and how each message from the worker changes it
//! ([`State::reduce`]). Everything the node sends is cleaned here, on arrival
//! ([`crate::text`]), so nothing drawn later has to remember to.

use std::collections::{BTreeSet, VecDeque};

use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::proto::{
    self, AddOk, Call, Class, ErrorCode, HelloOk, ListOk, Reason, RemoveOk, SettingsGetOk,
    SettingsSetOk, StatusOk,
};
use crate::text;
use crate::worker::{Msg, Refusal};

/// The notices kept; the newest is shown.
pub const NOTICES: usize = 5;

/// Where the connection stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Conn {
    Connecting,
    Up,
    /// Not connected, and why (clean).
    Down(String),
}

/// One video as the window shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// Its address as the node sent it: what requests about it carry. Never drawn raw.
    pub a: String,
    /// Clean.
    pub title: String,
    pub state: proto::State,
    /// Clean.
    pub detail: Option<String>,
    pub paused: bool,
    /// Published by this node's creator keys: its files are never deleted from here.
    pub published: bool,
    pub size: u64,
    pub held: u64,
    pub received: u64,
    pub seeders: u32,
}

impl Row {
    fn of(v: proto::Video) -> Self {
        Self {
            title: text::title(&v.title),
            detail: v
                .detail
                .as_deref()
                .map(|d| text::line(d, text::DETAIL))
                .filter(|d| !d.is_empty()),
            state: v.state,
            paused: v.paused,
            published: v.reasons.contains(&Reason::Published),
            size: v.size,
            // Never more than the whole, once the whole is known.
            held: if v.size > 0 {
                v.held.min(v.size)
            } else {
                v.held
            },
            received: v.received,
            seeders: v.seeders,
            a: v.a,
        }
    }

    /// Downloading: on its way and not paused.
    pub fn downloading(&self) -> bool {
        !self.paused && matches!(self.state, proto::State::Resolving | proto::State::Fetching)
    }

    /// Seeding, in any of the states that serve.
    pub fn seeding(&self) -> bool {
        !self.paused
            && matches!(
                self.state,
                proto::State::Seeding
                    | proto::State::Unannounced
                    | proto::State::AwaitingRelay
                    | proto::State::Serving
            )
    }

    /// How much of it is held, 0.0 to 1.0; `None` while its size is not known.
    pub fn progress(&self) -> Option<f32> {
        (self.size > 0).then(|| (self.held as f64 / self.size as f64).clamp(0.0, 1.0) as f32)
    }

    /// The video's own id, the last part of its address, clean: what a row without a
    /// title can be told apart by.
    pub fn id(&self) -> String {
        text::line(self.a.rsplit(':').next().unwrap_or(""), 64)
    }
}

/// A line at the foot of the window about something that happened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub text: String,
    /// Something failed.
    pub bad: bool,
}

#[derive(Debug, Default)]
pub struct State {
    pub conn: Option<Conn>,
    pub hello: Option<HelloOk>,
    pub status: Option<StatusOk>,
    pub rows: Vec<Row>,
    /// The node listed only its first [`proto::MAX_LISTED`].
    pub truncated: bool,
    pub held_bytes: Option<u64>,
    pub cap_bytes: Option<u64>,
    pub settings: Option<SettingsGetOk>,
    /// Why the node refused the last `settings.get` (clean), until one is answered.
    pub settings_refused: Option<String>,
    pub notices: VecDeque<Notice>,
    /// Requests sent and not yet answered, as `"<method> <address>"`.
    pending: BTreeSet<String>,
    /// A `settings.set` was answered (or lost), and no `settings.get` since has said what
    /// the node has now.
    resync: bool,
    /// The node answered `shutdown`.
    pub stopped: bool,
}

impl State {
    pub fn new() -> Self {
        Self {
            conn: Some(Conn::Connecting),
            ..Self::default()
        }
    }

    pub fn conn(&self) -> &Conn {
        self.conn.as_ref().unwrap_or(&Conn::Connecting)
    }

    pub fn up(&self) -> bool {
        self.conn() == &Conn::Up
    }

    /// The node offers capability `cap`.
    pub fn offers(&self, cap: &str) -> bool {
        self.up() && self.hello.as_ref().is_some_and(|h| h.has(cap))
    }

    /// Setting `name` was fixed on the node's command line.
    pub fn pinned(&self, name: &str) -> bool {
        let named = |list: &[String]| list.iter().any(|p| p == name);
        self.hello.as_ref().is_some_and(|h| named(&h.pinned))
            || self.settings.as_ref().is_some_and(|s| named(&s.pinned))
    }

    /// Note that `call` was sent, so its button waits for the answer.
    pub fn begin(&mut self, call: &Call) {
        self.pending.insert(key(call));
    }

    /// A request `method` about video `a` is waiting for its answer.
    pub fn waiting(&self, method: &str, a: &str) -> bool {
        self.pending.contains(&format!("{method} {a}"))
    }

    /// A save of the options is on its way, or done and not yet read back: the form waits.
    pub fn saving(&self) -> bool {
        self.resync
            || self
                .pending
                .contains(&key(&Call::SettingsSet(Default::default())))
    }

    /// Any request about video `a` is waiting.
    pub fn busy(&self, a: &str) -> bool {
        self.pending
            .iter()
            .any(|k| k.split_once(' ').is_some_and(|(_, x)| x == a))
    }

    pub fn notice(&mut self, text: impl Into<String>, bad: bool) {
        self.notices.push_back(Notice {
            text: text.into(),
            bad,
        });
        while self.notices.len() > NOTICES {
            self.notices.pop_front();
        }
    }

    /// What a message from the worker changes.
    pub fn reduce(&mut self, msg: Msg) {
        match msg {
            Msg::Up(hello) => {
                self.conn = Some(Conn::Up);
                self.hello = Some(clean_hello(hello));
                self.stopped = false;
                // The options are this connection's node's to give: it may have restarted
                // with others. Until it gives them there is no form; a save whose outcome is
                // in doubt still waits for them.
                self.settings = None;
                self.settings_refused = None;
            }
            Msg::Down(why) => {
                // Whatever was in flight is lost with the connection.
                self.pending.clear();
                self.status = None;
                self.conn = Some(Conn::Down(text::line(&why, text::DETAIL)));
            }
            Msg::Answer {
                call,
                result,
                polled,
            } => {
                self.pending.remove(&key(&call));
                // Whatever came of it, the worker reads the options back next.
                self.resync |= matches!(call, Call::SettingsSet(_));
                match result {
                    Ok(value) => self.answered(&call, value),
                    // Shown in Options until a read is answered; the worker asks again.
                    Err(r) if matches!(call, Call::SettingsGet) => {
                        self.settings_refused = Some(text::line(&r.text, text::DETAIL));
                    }
                    // A poll that fails says so once on the connection, not every tick.
                    Err(_) if polled => {}
                    Err(r) => self.refused(&call, &r),
                }
            }
            Msg::Unknown(call) => {
                self.pending.remove(&key(&call));
                self.resync |= matches!(call, Call::SettingsSet(_));
                let text = match call.class() {
                    // Said once the node no longer holds how it went (`docs/nfx/control.md`
                    // §4.9).
                    _ if matches!(call, Call::Publish(_)) => format!(
                        "{}: whether it was done is not known; the node's log has the cause, if there was one",
                        action(&call)
                    ),
                    Class::Read => format!("{} failed: the connection was lost", action(&call)),
                    Class::Change | Class::Destructive => format!(
                        "{}: the connection was lost before the node answered, so whether it was done is not known",
                        action(&call)
                    ),
                };
                self.notice(text, true);
            }
        }
    }

    fn answered(&mut self, call: &Call, value: Value) {
        let unreadable = |s: &mut Self| {
            s.notice(
                format!("{}: the node's answer could not be read", action(call)),
                true,
            );
        };
        match call {
            Call::List(_) => {
                let Some(list) = read::<ListOk>(value) else {
                    return unreadable(self);
                };
                if !list.unchanged {
                    let mut videos = list.videos.unwrap_or_default();
                    videos.truncate(proto::MAX_LISTED);
                    self.rows = videos.into_iter().map(Row::of).collect();
                    self.truncated = list.truncated;
                }
                self.held_bytes = list.held_bytes.or(self.held_bytes);
                self.cap_bytes = list.cap_bytes.or(self.cap_bytes);
            }
            Call::Status => match read::<StatusOk>(value) {
                Some(status) => self.status = Some(status),
                None => unreadable(self),
            },
            Call::SettingsGet => match read::<SettingsGetOk>(value) {
                Some(mut s) => {
                    for list in [&mut s.settings.relays, &mut s.settings.iroh_relays] {
                        list.truncate(proto::limit::RELAYS);
                        for url in list.iter_mut() {
                            *url = text::line(url, proto::limit::URL);
                        }
                    }
                    s.pinned.truncate(8);
                    self.settings = Some(s);
                    self.settings_refused = None;
                    self.resync = false;
                }
                // As a refusal: Options says why it has none yet, and a save waits on.
                None => {
                    self.settings_refused = Some("the node's answer could not be read".into());
                }
            },
            Call::Add(v) => match read::<AddOk>(value) {
                Some(_) => self.notice(
                    format!("Added {}: downloading, then seeding", short_a(&v.a)),
                    false,
                ),
                None => unreadable(self),
            },
            Call::Pause(v) => self.notice(format!("Paused {}", short_a(&v.a)), false),
            Call::Resume(v) => self.notice(format!("Resumed {}", short_a(&v.a)), false),
            Call::Remove(r) => match read::<RemoveOk>(value) {
                Some(ok) if ok.deleted_bytes > 0 => self.notice(
                    format!(
                        "Removed {} and deleted {}",
                        short_a(&r.a),
                        text::bytes(ok.deleted_bytes)
                    ),
                    false,
                ),
                Some(_) => self.notice(format!("Removed {}; its files stay", short_a(&r.a)), false),
                None => unreadable(self),
            },
            Call::SettingsSet(_) => match read::<SettingsSetOk>(value) {
                Some(ok) if ok.restarted => self.notice("Options saved; the node restarted", false),
                Some(_) => self.notice("Options saved", false),
                None => unreadable(self),
            },
            Call::Shutdown => {
                self.stopped = true;
                self.notice("The node is stopping", false);
            }
            Call::Hello(_)
            | Call::Sources(_)
            | Call::Routes(_)
            | Call::Lookup(_)
            | Call::Keys
            | Call::KeyCreate
            | Call::Publish(_)
            | Call::PublishStatus(_) => {}
        }
    }

    fn refused(&mut self, call: &Call, r: &Refusal) {
        let why = match r.code {
            Some(ErrorCode::Conflict) if matches!(call, Call::Add(_)) => {
                "the node holds it already".into()
            }
            Some(ErrorCode::OverCap) => {
                "it would not fit under the storage cap (nothing was removed to make room)".into()
            }
            Some(ErrorCode::Denied) if matches!(call, Call::Remove(_)) => {
                "a video published from this node keeps its files".into()
            }
            Some(ErrorCode::Pinned) => format!("{} (fixed on the node's command line)", r.text),
            _ => r.text.clone(),
        };
        self.notice(format!("{} failed: {why}", action(call)), true);
    }
}

/// `hello` with every string cleaned and every list capped.
fn clean_hello(mut h: HelloOk) -> HelloOk {
    h.version = text::line(&h.version, 40);
    h.node = h.node.map(|n| text::short(&n, 64));
    for list in [&mut h.caps, &mut h.pinned, &mut h.namespaces] {
        list.truncate(16);
        for s in list.iter_mut() {
            *s = text::line(s, proto::limit::NAMESPACE);
        }
    }
    h
}

fn read<T: DeserializeOwned>(value: Value) -> Option<T> {
    serde_json::from_value(value).ok()
}

fn key(call: &Call) -> String {
    let a = match call {
        Call::Add(v) | Call::Pause(v) | Call::Resume(v) | Call::Sources(v) | Call::Routes(v) => {
            v.a.as_str()
        }
        Call::Remove(r) => r.a.as_str(),
        _ => "",
    };
    format!("{} {a}", call.method())
}

/// What a request does, for people.
pub fn action(call: &Call) -> &'static str {
    match call {
        Call::Hello(_) => "Connecting",
        Call::Status | Call::List(_) => "Reading the library",
        Call::Sources(_) | Call::Routes(_) => "Reading the details",
        Call::SettingsGet => "Reading the options",
        Call::SettingsSet(_) => "Saving the options",
        Call::Lookup(_) => "Looking up the creator",
        Call::Add(_) => "Adding",
        Call::Pause(_) => "Pausing",
        Call::Resume(_) => "Resuming",
        Call::Remove(_) => "Removing",
        Call::Keys => "Reading the creator keys",
        Call::KeyCreate => "Making a creator key",
        Call::Publish(_) => "Publishing",
        Call::PublishStatus(_) => "Reading how a publish went",
        Call::Shutdown => "Stopping the node",
    }
}

/// An address as a notice names it: the video's id, clean.
fn short_a(a: &str) -> String {
    let id = text::line(a.rsplit(':').next().unwrap_or(""), 48);
    if id.is_empty() {
        "the video".into()
    } else {
        format!("“{id}”")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::Fake;
    use crate::proto::{List, Remove, VideoRef};

    fn answer(fake: &mut Fake, call: Call) -> Msg {
        let result = fake.answer(&call).map_err(|e| Refusal {
            code: Some(e.code),
            text: crate::socket::refusal(&e),
        });
        Msg::Answer {
            call,
            result,
            polled: false,
        }
    }

    fn listed(fake: &mut Fake) -> State {
        let mut s = State::new();
        let hello = fake
            .answer(&Call::Hello(proto::Hello {
                proto: 1,
                client: "t".into(),
            }))
            .unwrap();
        s.reduce(Msg::Up(serde_json::from_value(hello).unwrap()));
        s.reduce(answer(fake, Call::List(List::default())));
        s
    }

    #[test]
    fn titles_and_details_are_clean_on_arrival() {
        let mut fake = Fake::new();
        let s = listed(&mut fake);
        assert_eq!(s.rows.len(), 4);
        let disguised = s.rows.iter().find(|r| r.a.ends_with(":disguised")).unwrap();
        assert_eq!(disguised.title, "Holidaygpj.exe");
        let gone = s.rows.iter().find(|r| r.a.ends_with(":gone")).unwrap();
        assert_eq!(
            gone.detail.as_deref(),
            Some("no seeder answered within 60 s")
        );
        assert!(s.rows[0].published && !s.rows[1].published);
        assert_eq!(s.rows[1].progress(), Some(1.0 / 3.0));
        assert!(s.rows[1].downloading() && s.rows[0].seeding());
    }

    #[test]
    fn an_unchanged_list_keeps_the_rows_and_a_change_replaces_them() {
        let mut fake = Fake::new();
        let mut s = listed(&mut fake);
        s.reduce(answer(
            &mut fake,
            Call::List(List {
                rev: Some(1),
                cursor: None,
            }),
        ));
        assert_eq!(s.rows.len(), 4);
        let a = s.rows[1].a.clone();
        let pause = Call::Pause(VideoRef { a: a.clone() });
        s.begin(&pause);
        assert!(s.waiting("pause", &a) && s.busy(&a));
        s.reduce(answer(&mut fake, pause));
        assert!(!s.busy(&a));
        assert_eq!(s.notices.back().unwrap().text, "Paused “salt-flats”");
        s.reduce(answer(
            &mut fake,
            Call::List(List {
                rev: Some(1),
                cursor: None,
            }),
        ));
        assert!(s.rows[1].paused && !s.rows[1].downloading());
    }

    #[test]
    fn a_refusal_says_what_failed_in_the_window_s_own_words() {
        let mut fake = Fake::new();
        let mut s = listed(&mut fake);
        let published = s.rows[0].a.clone();
        s.reduce(answer(
            &mut fake,
            Call::Remove(Remove {
                a: published,
                delete_files: true,
            }),
        ));
        let n = s.notices.back().unwrap();
        assert!(n.bad);
        assert_eq!(
            n.text,
            "Removing failed: a video published from this node keeps its files"
        );
        let held = s.rows[1].a.clone();
        s.reduce(answer(&mut fake, Call::Add(VideoRef { a: held })));
        assert_eq!(
            s.notices.back().unwrap().text,
            "Adding failed: the node holds it already"
        );
        s.reduce(answer(
            &mut fake,
            Call::Add(VideoRef {
                a: "not an address".into(),
            }),
        ));
        assert_eq!(
            s.notices.back().unwrap().text,
            "Adding failed: a value was refused (a)"
        );
        for _ in 0..10 {
            s.notice("x", false);
        }
        assert_eq!(s.notices.len(), NOTICES);
    }

    #[test]
    fn a_lost_connection_forgets_what_was_in_flight_and_a_poll_fails_quietly() {
        let mut fake = Fake::new();
        let mut s = listed(&mut fake);
        let a = s.rows[0].a.clone();
        s.begin(&Call::Resume(VideoRef { a: a.clone() }));
        s.reduce(Msg::Down("connection reset\u{202e}".into()));
        assert_eq!(s.conn(), &Conn::Down("connection reset".into()));
        assert!(!s.busy(&a) && !s.up() && !s.offers(proto::cap::LIBRARY));
        let before = s.notices.len();
        s.reduce(Msg::Answer {
            call: Call::Status,
            result: Err(Refusal {
                code: None,
                text: "x".into(),
            }),
            polled: true,
        });
        assert_eq!(s.notices.len(), before);
    }

    #[test]
    fn a_new_cap_reaches_the_library_on_its_next_read() {
        let mut fake = Fake::new();
        let mut s = listed(&mut fake);
        assert_eq!(s.cap_bytes, Some(50 << 30));
        s.reduce(answer(
            &mut fake,
            Call::SettingsSet(proto::SettingsSet {
                settings: proto::SettingsPatch {
                    cap_bytes: Some(60 << 30),
                    ..Default::default()
                },
            }),
        ));
        s.reduce(answer(
            &mut fake,
            Call::List(List {
                rev: Some(1),
                cursor: None,
            }),
        ));
        assert_eq!(s.cap_bytes, Some(60 << 30));
    }

    #[test]
    fn a_lost_change_says_its_outcome_is_not_known() {
        let mut fake = Fake::new();
        let mut s = listed(&mut fake);
        let remove = Call::Remove(Remove {
            a: s.rows[1].a.clone(),
            delete_files: true,
        });
        s.begin(&remove);
        s.reduce(Msg::Unknown(remove));
        assert!(!s.busy(&s.rows[1].a.clone()));
        let n = s.notices.back().unwrap();
        assert!(n.bad);
        assert_eq!(
            n.text,
            "Removing: the connection was lost before the node answered, so whether it was done is not known"
        );
        assert!(!n.text.contains("failed"));
        // A read lost is only a read that failed.
        s.reduce(Msg::Unknown(Call::Keys));
        assert_eq!(
            s.notices.back().unwrap().text,
            "Reading the creator keys failed: the connection was lost"
        );
    }

    #[test]
    fn options_wait_from_a_save_until_they_are_read_back() {
        let mut fake = Fake::new();
        let mut s = listed(&mut fake);
        s.reduce(answer(&mut fake, Call::SettingsGet));
        assert!(!s.saving());
        let save = Call::SettingsSet(proto::SettingsSet {
            settings: proto::SettingsPatch {
                seeding: Some(false),
                ..Default::default()
            },
        });
        s.begin(&save);
        assert!(s.saving());
        s.reduce(answer(&mut fake, save.clone()));
        assert!(s.saving(), "answered, not yet read back");
        // A refused read back keeps it waiting, and says why.
        s.reduce(Msg::Answer {
            call: Call::SettingsGet,
            result: Err(Refusal {
                code: Some(ErrorCode::Unavailable),
                text: "the node cannot do it now\u{202e}".into(),
            }),
            polled: true,
        });
        assert!(s.saving());
        assert_eq!(
            s.settings_refused.as_deref(),
            Some("the node cannot do it now")
        );
        s.reduce(answer(&mut fake, Call::SettingsGet));
        assert!(!s.saving() && s.settings_refused.is_none());
        assert!(!s.settings.as_ref().unwrap().settings.seeding);
        // A save whose answer was lost waits for the read on the next connection.
        s.begin(&save);
        s.reduce(Msg::Unknown(save));
        s.reduce(Msg::Down("gone".into()));
        assert!(s.saving());
        s.reduce(answer(&mut fake, Call::SettingsGet));
        assert!(!s.saving());
    }

    #[test]
    fn a_refused_first_read_of_the_options_is_kept_until_one_is_answered() {
        let mut fake = Fake::new();
        let mut s = listed(&mut fake);
        s.reduce(Msg::Answer {
            call: Call::SettingsGet,
            result: Err(Refusal {
                code: Some(ErrorCode::Internal),
                text: "the node failed".into(),
            }),
            polled: true,
        });
        assert!(s.settings.is_none());
        assert_eq!(s.settings_refused.as_deref(), Some("the node failed"));
        // No notice: it is shown in Options.
        assert!(s.notices.is_empty());
        s.reduce(answer(&mut fake, Call::SettingsGet));
        assert!(s.settings.is_some() && s.settings_refused.is_none());
        // An answer that cannot be read is shown the same way, and a save waits on.
        s.begin(&Call::SettingsSet(Default::default()));
        s.reduce(Msg::Answer {
            call: Call::SettingsSet(Default::default()),
            result: Ok(serde_json::json!({"restarted": true})),
            polled: false,
        });
        s.reduce(Msg::Answer {
            call: Call::SettingsGet,
            result: Ok(serde_json::json!({})),
            polled: true,
        });
        assert!(s.saving());
        assert_eq!(
            s.settings_refused.as_deref(),
            Some("the node's answer could not be read")
        );
    }

    #[test]
    fn a_new_connection_forgets_the_options_and_a_save_in_doubt_still_waits() {
        let mut fake = Fake::new();
        let mut s = listed(&mut fake);
        s.reduce(answer(&mut fake, Call::SettingsGet));
        let save = Call::SettingsSet(proto::SettingsSet::default());
        s.begin(&save);
        s.reduce(Msg::Unknown(save));
        s.reduce(Msg::Down("gone".into()));
        assert!(s.settings.is_some() && s.saving());
        let hello = s.hello.clone().unwrap();
        s.reduce(Msg::Up(hello));
        assert!(s.settings.is_none() && s.settings_refused.is_none());
        assert!(s.saving());
        s.reduce(Msg::Answer {
            call: Call::SettingsGet,
            result: Err(Refusal {
                code: Some(ErrorCode::Unavailable),
                text: "the node cannot do it now".into(),
            }),
            polled: true,
        });
        assert!(s.settings.is_none() && s.saving());
        s.reduce(answer(&mut fake, Call::SettingsGet));
        assert!(s.settings.is_some() && !s.saving());
    }

    #[test]
    fn a_publish_whose_outcome_the_node_no_longer_holds_says_where_to_look() {
        let mut s = State::new();
        s.reduce(Msg::Unknown(Call::Publish(proto::Publish {
            attempt: "0".repeat(proto::ATTEMPT_HEX),
            package: "/srv/package".into(),
            key: "npub1".into(),
            title: "t".into(),
            description: None,
            alt: None,
            tags: Vec::new(),
        })));
        let n = s.notices.back().unwrap();
        assert!(n.bad);
        assert_eq!(
            n.text,
            "Publishing: whether it was done is not known; the node's log has the cause, if there was one"
        );
    }

    #[test]
    fn hello_from_a_hostile_node_is_cleaned_and_capped() {
        let mut s = State::new();
        s.reduce(Msg::Up(HelloOk {
            proto: 1,
            version: format!("9.9\u{202e}{}", "v".repeat(500)),
            node: Some("<script>".into()),
            caps: vec!["library".into(); 100],
            pinned: vec!["relays".into()],
            namespaces: vec!["nfx:testnet:1\u{200b}".into()],
        }));
        let h = s.hello.as_ref().unwrap();
        assert_eq!(h.version.chars().count(), 40);
        assert_eq!(h.node.as_deref(), Some("?"));
        assert_eq!(h.caps.len(), 16);
        assert_eq!(h.namespaces, ["nfx:testnet:1"]);
        assert!(s.pinned("relays") && !s.pinned("seeding"));
    }
}
