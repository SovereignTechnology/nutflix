//! The thread that talks to the node, so the window never waits on a socket.
//!
//! It holds the one connection, asks for the library every [`LIST_EVERY`] (an unchanged
//! library answers in a few bytes) and the status every [`STATUS_EVERY`], sends what the
//! window asks for in between, and reconnects when the node goes away. It asks only for
//! what the node's `hello` offers, and never more often than the protocol lets it: at most
//! [`MAX_PER_SEC`] requests a second on a connection, polls, pages and the window's own
//! requests together, and a pass of `list` at most every [`PASS_EVERY`]. A request from the
//! window waits for no more than one page of a pass: the pass stops there and is read again
//! after it. A `publish` can take the node minutes, and it answers nothing else on that
//! connection meanwhile: one not answered at once is left to the node, and the worker goes
//! on over a new connection. That one, and one whose answer was lost, is never sent again:
//! how it went is read by its attempt with `publish.status`, from the node that was sent it.
//!
//! Another node may answer the next time it connects. A change goes only to the node the
//! window showed when it was asked for: to any other it is not sent, and the window is told.
//! So does a `lookup`: the node's relays see which creator is asked about.
//! A node that does not say which it is counts as another at each connection.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::proto::{
    Call, ErrorBody, ErrorCode, HelloOk, List, ListOk, MAX_LIST_PAGES, MAX_LISTED, MAX_PER_SEC,
    Publish, PublishStatus, PublishStatusOk, SettingsGetOk, cap,
};
use crate::socket::{self, Error};

/// How often the library is asked for.
pub const LIST_EVERY: Duration = Duration::from_secs(2);
/// The least time between the starts of two passes of `list` (`docs/nfx/control.md` §4.3):
/// a change or a refresh asked for sooner waits for it.
pub const PASS_EVERY: Duration = Duration::from_secs(1);
/// How often the node's status is asked for.
pub const STATUS_EVERY: Duration = Duration::from_secs(5);
/// How long it waits before connecting again.
pub const RETRY: Duration = Duration::from_secs(2);
/// How long it waits to ask for the options again after the node refused them; each
/// refusal doubles it, up to [`SETTINGS_RETRY_MAX`].
pub const SETTINGS_RETRY: Duration = Duration::from_secs(1);
pub const SETTINGS_RETRY_MAX: Duration = Duration::from_secs(30);
/// How often a publish whose answer has not come is asked about (`docs/nfx/control.md` §4.9).
pub const PUBLISH_STATUS_EVERY: Duration = Duration::from_secs(1);
/// How often a node that keeps no library is asked for its options. It answers neither `list`
/// nor `status`, and a node closes a connection it hears nothing on
/// ([`proto::IDLE_SECS`](crate::proto::IDLE_SECS)).
const KEEP_EVERY: Duration = Duration::from_secs(20);

/// A connection requests travel over: a node's socket, or [`crate::fake::Fake`].
pub trait Link: Send {
    fn hello(&self) -> &HelloOk;
    fn call(&mut self, call: &Call) -> Result<Value, Error>;
}

impl Link for socket::Client {
    fn hello(&self) -> &HelloOk {
        socket::Client::hello(self)
    }

    fn call(&mut self, call: &Call) -> Result<Value, Error> {
        socket::Client::call(self, call)
    }
}

/// Makes a connection, each time the worker needs one.
pub type Connect = Box<dyn FnMut() -> Result<Box<dyn Link>, Error> + Send>;

/// From the window to the worker.
#[derive(Debug)]
pub enum Cmd {
    /// Send this request; a change or a `lookup` only to this node, the one the window showed
    /// when it was asked for.
    Do { call: Call, node: Which },
    /// Ask for the library now, not at the next tick.
    Refresh,
}

/// Which node answers on a connection, as far as that can be told: by the key its `hello`
/// gives. One that gives none is known by the connection alone, as whichever answers on the
/// next may be another.
#[derive(Debug, Clone, Default)]
pub struct Which {
    key: Option<String>,
    /// The connections made up to this one, itself among them; 0 before the first.
    connection: u64,
}

impl Which {
    /// Sure to be the same node as `other`.
    fn is(&self, other: &Self) -> bool {
        match (&self.key, &other.key) {
            (Some(one), Some(other)) => one == other,
            (None, None) => self.connection == other.connection,
            _ => false,
        }
    }
}

/// Why a request got no result, as the window shows it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Refusal {
    /// The node's code, when the node refused it.
    pub code: Option<ErrorCode>,
    /// The parameter the node named, as it sent it: to compare with, never to show.
    pub field: Option<String>,
    /// One line for people, already clean.
    pub text: String,
}

impl From<&Error> for Refusal {
    fn from(e: &Error) -> Self {
        let node = match e {
            Error::Node(body) => Some(body),
            _ => None,
        };
        Self {
            code: node.map(|b| b.code),
            field: node.and_then(|b| b.field.clone()),
            text: e.to_string(),
        }
    }
}

/// From the worker to the window.
#[derive(Debug)]
pub enum Msg {
    /// Connected; what the node said to `hello`.
    Up(HelloOk),
    /// Not connected, and why: the connection failed or was lost. Sent once per reason.
    Down(String),
    /// The answer to a request. `polled` when the worker asked on its own.
    Answer {
        call: Call,
        result: Result<Value, Refusal>,
        polled: bool,
    },
    /// A request the window sent, and the connection was lost before its answer came:
    /// whether the node did it is not known. It is not sent again. Comes before the
    /// [`Msg::Down`] that says why. A `publish` is read back by its attempt instead, once
    /// connected again: it comes as its own [`Msg::Answer`] then, however long the node was at
    /// it, and as this only when the node no longer holds how it went.
    Unknown(Call),
    /// The node says that it is at the publish with this attempt, whose answer did not come at
    /// once: from here on it goes on with it, window or not. Sent each time it says so.
    Running(String),
    /// An `add` the window sent that never went out, for want of a node: it is the window's to
    /// send again.
    Unsent(Call),
}

/// The window's end of a worker. Dropping it stops the thread at its next wake.
pub struct Worker {
    tx: Sender<Cmd>,
    rx: Receiver<Msg>,
    /// The node the window shows: the one of the last [`Msg::Up`] it took. There is one of
    /// those for each connection, so counting them here gives the thread's number for it.
    node: RefCell<Which>,
    _thread: JoinHandle<()>,
}

impl Worker {
    /// Start a worker that connects with `connect` and calls `wake` after each message, so
    /// the window redraws.
    pub fn spawn(connect: Connect, wake: impl Fn() + Send + 'static) -> Self {
        Self::keeping(connect, wake, KEEP_EVERY)
    }

    /// [`Worker::spawn`], with `keep` for [`KEEP_EVERY`].
    fn keeping(connect: Connect, wake: impl Fn() + Send + 'static, keep: Duration) -> Self {
        let (tx, cmds) = mpsc::channel();
        let (msgs, rx) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("node".into())
            .spawn(move || run(connect, &cmds, &msgs, &wake, keep))
            .expect("a thread to talk to the node");
        Self {
            tx,
            rx,
            node: RefCell::default(),
            _thread: thread,
        }
    }

    /// Send `call` to the node the window shows. Should another answer by the time it goes
    /// out, or one that may be another ([`Which`]), a change or a `lookup` is not sent to that
    /// one: its answer is a [`Refusal`] that says so.
    pub fn send(&self, call: Call) {
        let node = self.node.borrow().clone();
        let _ = self.tx.send(Cmd::Do { call, node });
    }

    /// Ask for the library now.
    pub fn refresh(&self) {
        let _ = self.tx.send(Cmd::Refresh);
    }

    /// The messages that arrived since the last call.
    pub fn drain(&self) -> Vec<Msg> {
        let msgs: Vec<Msg> = self.rx.try_iter().collect();
        for msg in &msgs {
            if let Msg::Up(hello) = msg {
                let mut node = self.node.borrow_mut();
                node.key.clone_from(&hello.node);
                node.connection += 1;
            }
        }
        msgs
    }
}

/// The requests one connection may still make: at most [`MAX_PER_SEC`] in any second
/// (`docs/nfx/control.md` §2), shared by every poll, every page of a `list` pass and every
/// request from the window. Each is counted from when its answer came, which is no earlier
/// than when the node counted it, so a request is never early by the node's clock.
struct Budget {
    answered: VecDeque<Instant>,
}

impl Budget {
    /// The budget of a connection that has just said `hello`.
    fn new() -> Self {
        Self {
            answered: VecDeque::from([Instant::now()]),
        }
    }

    /// Wait until one more request fits the second before it.
    fn wait(&mut self) {
        let most = MAX_PER_SEC as usize;
        while self.answered.len() >= most {
            let oldest = self.answered[0];
            let free = oldest + Duration::from_secs(1);
            let now = Instant::now();
            if now >= free {
                self.answered.pop_front();
            } else {
                std::thread::sleep(free - now);
            }
        }
    }

    /// Send `call` over `link` once it fits.
    fn call(&mut self, link: &mut dyn Link, call: &Call) -> Result<Value, Error> {
        self.wait();
        let result = link.call(call);
        self.answered.push_back(Instant::now());
        result
    }
}

/// What became of one request.
enum Asked {
    /// The node answered with a result; the connection is fine.
    Answered,
    /// The node refused it; the connection is fine.
    Refused,
    /// A pass of `list` stopped at a page because the window asked for something: none of
    /// it was sent on. The request, to ask again.
    Interrupted(Call),
    /// The connection is gone, or the far end stopped speaking the protocol.
    Lost(String),
    /// A `publish` the node is still at: this connection answers nothing until it is done.
    Left,
    /// The window is gone.
    Quit,
}

/// A `publish` whose answer has not come, and the node that was sent it, by its key: a node
/// without one takes no `publish`.
struct Unread {
    publish: Publish,
    node: Option<String>,
}

/// How a connection ended.
enum Gone {
    /// It was lost, and why.
    Lost(String),
    /// The worker let go of it, the node being at a `publish`.
    Left,
}

fn run(
    mut connect: Connect,
    cmds: &Receiver<Cmd>,
    msgs: &Sender<Msg>,
    wake: &dyn Fn(),
    keep: Duration,
) {
    let send = |m: Msg| {
        let ok = msgs.send(m).is_ok();
        wake();
        ok
    };
    let mut down: Option<String> = None;
    // Publishes the window sent whose answer has not come: left to the node, or lost with its
    // connection. How each went is read by its attempt, at most every PUBLISH_STATUS_EVERY,
    // while the node that was sent it answers.
    let mut unread: Vec<Unread> = Vec::new();
    let mut next_recover = Instant::now();
    // Requests from the window taken while a pass of `list` was read: they go first.
    let mut queued: VecDeque<Cmd> = VecDeque::new();
    let mut connection = 0;
    loop {
        let mut link = match connect() {
            Ok(link) => link,
            Err(e) => {
                let why = e.to_string();
                if down.as_deref() != Some(why.as_str()) {
                    if !send(Msg::Down(why.clone())) {
                        return;
                    }
                    down = Some(why);
                }
                if !idle(cmds, &mut queued, RETRY, &send) {
                    return;
                }
                continue;
            }
        };
        let mut budget = Budget::new();
        let hello = link.hello().clone();
        connection += 1;
        let here = Which {
            key: hello.node.clone(),
            connection,
        };
        if !send(Msg::Up(hello.clone())) {
            return;
        }
        // Whatever ends this connection is news, in the words of the last loss too.
        down = None;
        let offers = |call: &Call| call.cap().is_none_or(|cap| hello.has(cap));
        let holds = |unread: &[Unread]| unread.iter().any(|u| u.node == hello.node);
        let mut rev: Option<u64> = None;
        let mut next_list = Instant::now();
        // When the last pass was answered: the node had its first page by then, so a pass
        // [`PASS_EVERY`] after it is never early by the node's clock.
        let mut last_pass: Option<Instant> = None;
        let mut next_status = Instant::now();
        // Read once on each connection, again after each save, and again after a refusal; and
        // every KEEP_EVERY of a node that is asked for nothing else.
        let mut next_settings = Some(Instant::now());
        let mut settings_wait = SETTINGS_RETRY;
        // The soonest a pass asked for now may start.
        let soonest = |last: Option<Instant>| {
            let now = Instant::now();
            last.map_or(now, |t| (t + PASS_EVERY).max(now))
        };
        let gone = 'connected: loop {
            let now = Instant::now();
            if holds(&unread) && now >= next_recover {
                let offered = hello.has(cap::PUBLISH);
                let asked = recover(&mut *link, &mut budget, offered, &mut unread, &send);
                next_recover = Instant::now() + PUBLISH_STATUS_EVERY;
                match asked {
                    Asked::Lost(why) => break 'connected Gone::Lost(why),
                    Asked::Quit => return,
                    _ => {}
                }
            }
            let mut polls = Vec::new();
            if next_settings.is_some_and(|t| now >= t) {
                polls.push(Call::SettingsGet);
                next_settings = None;
            }
            if now >= next_status {
                polls.push(Call::Status);
                next_status = now + STATUS_EVERY;
            }
            if now >= next_list {
                polls.push(Call::List(List { rev, cursor: None }));
                next_list = now + LIST_EVERY;
            }
            for call in polls.into_iter().filter(|c| offers(c)) {
                let settings = matches!(call, Call::SettingsGet);
                let pass = matches!(call, Call::List(_));
                if pass {
                    // The next regular pass comes LIST_EVERY after this one starts.
                    budget.wait();
                    next_list = Instant::now() + LIST_EVERY;
                }
                let mut window = || waiting(cmds, &mut queued);
                let asked = ask(
                    &mut *link,
                    &mut budget,
                    call,
                    true,
                    &mut rev,
                    &send,
                    &mut window,
                );
                if pass {
                    let answered = Instant::now();
                    last_pass = Some(answered);
                    next_list = next_list.max(answered + PASS_EVERY);
                }
                match asked {
                    Asked::Answered if settings => {
                        settings_wait = SETTINGS_RETRY;
                        if !hello.has(cap::LIBRARY) {
                            next_settings = Some(Instant::now() + keep);
                        }
                    }
                    Asked::Refused if settings => {
                        next_settings = Some(Instant::now() + settings_wait);
                        settings_wait = (settings_wait * 2).min(SETTINGS_RETRY_MAX);
                    }
                    Asked::Answered | Asked::Refused => {}
                    // The window's request goes first; the pass is read again, whole, as soon
                    // as one may start.
                    Asked::Interrupted(_) => next_list = soonest(last_pass),
                    Asked::Lost(why) => break 'connected Gone::Lost(why),
                    Asked::Left => break 'connected Gone::Left,
                    Asked::Quit => return,
                }
            }
            let recovering = holds(&unread).then_some(next_recover);
            let wait = [
                Some(next_list),
                Some(next_status),
                next_settings,
                recovering,
            ]
            .into_iter()
            .flatten()
            .min()
            .unwrap_or(next_list)
            .saturating_duration_since(Instant::now());
            let next = match queued.pop_front() {
                Some(cmd) => Ok(cmd),
                None => cmds.recv_timeout(wait),
            };
            match next {
                Ok(Cmd::Do { call, node }) => {
                    // A pass the window asks for keeps the interval the worker's own keep; a
                    // page after a cursor is part of a pass already started, and goes at once.
                    let pass = matches!(&call, Call::List(l) if l.cursor.is_none());
                    if pass {
                        std::thread::sleep(
                            soonest(last_pass).saturating_duration_since(Instant::now()),
                        );
                    }
                    let changes = !matches!(
                        call,
                        Call::Hello(_)
                            | Call::Status
                            | Call::List(_)
                            | Call::Sources(_)
                            | Call::Routes(_)
                            | Call::SettingsGet
                            | Call::Lookup(_)
                            | Call::Keys
                    );
                    if matches!(call, Call::SettingsSet(_)) {
                        next_settings = Some(Instant::now());
                        settings_wait = SETTINGS_RETRY;
                    }
                    // Asked for while another node was shown: this one was never meant, nor
                    // are its relays to see who is looked up. What else only reads is told of
                    // the node that answers, whichever that is.
                    let bound = changes || matches!(call, Call::Lookup(_));
                    if bound && !node.is(&here) {
                        let text = if node.key.is_none() && here.key.is_none() {
                            "the node that answers here now does not say whether it is the same one, so it was not sent"
                        } else {
                            "another node answers here now, so it was not sent"
                        };
                        let told = send(Msg::Answer {
                            call,
                            result: Err(Refusal {
                                text: text.into(),
                                ..Refusal::default()
                            }),
                            polled: false,
                        });
                        if !told {
                            return;
                        }
                        continue;
                    }
                    let publish = match &call {
                        Call::Publish(p) => Some(Unread {
                            publish: p.clone(),
                            node: hello.node.clone(),
                        }),
                        _ => None,
                    };
                    let mut window = || waiting(cmds, &mut queued);
                    let asked = ask(
                        &mut *link,
                        &mut budget,
                        call,
                        false,
                        &mut rev,
                        &send,
                        &mut window,
                    );
                    if pass {
                        let answered = Instant::now();
                        last_pass = Some(answered);
                        next_list = next_list.max(answered + PASS_EVERY);
                    }
                    match asked {
                        Asked::Answered | Asked::Refused => {}
                        // Asked again after what the window sent since.
                        Asked::Interrupted(call) => queued.push_back(Cmd::Do { call, node }),
                        Asked::Lost(why) => {
                            unread.extend(publish);
                            break 'connected Gone::Lost(why);
                        }
                        Asked::Left => {
                            unread.extend(publish);
                            // As often as it is asked about from then on.
                            next_recover = Instant::now() + PUBLISH_STATUS_EVERY;
                            break 'connected Gone::Left;
                        }
                        Asked::Quit => return,
                    }
                    if changes {
                        // Changes and refreshes that come close together share one pass.
                        next_list = next_list.min(soonest(last_pass));
                        next_status = Instant::now();
                    }
                }
                Ok(Cmd::Refresh) => next_list = next_list.min(soonest(last_pass)),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
        };
        drop(link);
        let why = match gone {
            Gone::Lost(why) => why,
            // Straight back, and the window hears of it only if there is no way back: it was
            // the worker that hung up.
            Gone::Left => continue,
        };
        if !send(Msg::Down(why.clone())) {
            return;
        }
        down = Some(why);
        // Not straight back: a node that is stopping, or one that drops each connection,
        // is not asked again in a tight loop.
        if !idle(cmds, &mut queued, RETRY / 4, &send) {
            return;
        }
    }
}

/// Whether the window has asked for something: what it sent since is taken into `queued`,
/// in order, to be done before anything else.
fn waiting(cmds: &Receiver<Cmd>, queued: &mut VecDeque<Cmd>) -> bool {
    queued.extend(cmds.try_iter());
    queued.iter().any(|c| matches!(c, Cmd::Do { .. }))
}

/// Wait `time` with no connection, answering each request at once with "not connected"
/// rather than holding it, those in `queued` first; an `add` goes back to the window, which
/// has others to send after it ([`Msg::Unsent`]). False when the window is gone.
fn idle(
    cmds: &Receiver<Cmd>,
    queued: &mut VecDeque<Cmd>,
    time: Duration,
    send: &dyn Fn(Msg) -> bool,
) -> bool {
    let until = Instant::now() + time;
    loop {
        let next = match queued.pop_front() {
            Some(cmd) => Ok(cmd),
            None => cmds.recv_timeout(until.saturating_duration_since(Instant::now())),
        };
        match next {
            Ok(Cmd::Do { call, .. }) => {
                let msg = match call {
                    Call::Add(_) => Msg::Unsent(call),
                    _ => Msg::Answer {
                        call,
                        result: Err(Refusal {
                            text: "not connected to a node".into(),
                            ..Refusal::default()
                        }),
                        polled: false,
                    },
                };
                if !send(msg) {
                    return false;
                }
            }
            Ok(Cmd::Refresh) => {}
            Err(RecvTimeoutError::Timeout) => return true,
            Err(RecvTimeoutError::Disconnected) => return false,
        }
    }
}

/// Send `call` and hand the window its answer. `rev` is the revision of the rows the window
/// was last given whole; `waiting` says whether the window has asked for something since,
/// and a pass of `list` stops at a page when it has.
fn ask(
    link: &mut dyn Link,
    budget: &mut Budget,
    call: Call,
    polled: bool,
    rev: &mut Option<u64>,
    send: &dyn Fn(Msg) -> bool,
    waiting: &mut dyn FnMut() -> bool,
) -> Asked {
    let result = match fetch(link, budget, &call, waiting) {
        // Stopped part way for the window: none of it is shown, and no revision is kept, so
        // the next pass reads the whole list.
        Ok(None) => {
            *rev = None;
            return Asked::Interrupted(call);
        }
        // Options that cannot be read are no answer: they are asked for again, as after a
        // refusal, and the window says why it still has none.
        Ok(Some((value, _)))
            if matches!(call, Call::SettingsGet)
                && serde_json::from_value::<SettingsGetOk>(value.clone()).is_err() =>
        {
            Err(Refusal {
                text: "the node's answer could not be read".into(),
                ..Refusal::default()
            })
        }
        Ok(Some((value, whole))) => {
            if let Call::List(asked) = &call {
                // `rev` is what the window shows: it applies every list in the order it is
                // sent, and only a list it was given whole sets `rev`. A list read only in
                // part keeps no revision, so the next pass reads it all; so does one read
                // from a cursor, which starts part way. `fetch` read it as a list, so its
                // revision is a list's. `unchanged` keeps a revision only when the request
                // carried it and it is the one the window shows: to a request with none, or
                // with another (one the window named itself, whose rows it never had), it
                // keeps none, and the next pass reads the whole list.
                let unchanged = value.get("unchanged").and_then(Value::as_bool) == Some(true);
                let shown = *rev;
                *rev = (whole && asked.cursor.is_none())
                    .then(|| value.get("rev").and_then(Value::as_u64))
                    .flatten()
                    .filter(|r| !unchanged || (asked.rev == Some(*r) && shown == Some(*r)));
            }
            Ok(value)
        }
        Err(e @ Error::Node(_)) => Err(Refusal::from(&e)),
        Err(Error::Unanswered) if matches!(call, Call::Publish(_)) => return Asked::Left,
        Err(e) => {
            // The window asked for it: say that its outcome is not known, before the
            // connection's loss is reported. A publish's is read back by its attempt
            // instead ([`recover`]).
            if !polled && !matches!(call, Call::Publish(_)) && !send(Msg::Unknown(call)) {
                return Asked::Quit;
            }
            return Asked::Lost(e.to_string());
        }
    };
    let asked = if result.is_ok() {
        Asked::Answered
    } else {
        Asked::Refused
    };
    if send(Msg::Answer {
        call,
        result,
        polled,
    }) {
        asked
    } else {
        Asked::Quit
    }
}

/// The node's answer to `call`, and whether it is whole. Every `list` reply is read as a
/// list before anything of it is kept, a reply of one page as much as one of many. A page
/// with more after it is followed to the last page and handed on as one list: the first
/// page's revision, so a list that changed while it was read is read again next time, and
/// every page's videos. A pass stops at [`MAX_LISTED`] videos or [`MAX_LIST_PAGES`] pages,
/// whatever the node sends, however many pages it took; such a list says `truncated` and is
/// not whole. Before each page after the first it asks `waiting`: when the window has asked
/// for something, the pass stops there, and there is no answer (`None`).
fn fetch(
    link: &mut dyn Link,
    budget: &mut Budget,
    call: &Call,
    waiting: &mut dyn FnMut() -> bool,
) -> Result<Option<(Value, bool)>, Error> {
    let first = budget.call(link, call)?;
    if !matches!(call, Call::List(_)) {
        return Ok(Some((first, true)));
    }
    let bad = |_: serde_json::Error| Error::Protocol("list");
    let mut list: ListOk = serde_json::from_value(first).map_err(bad)?;
    let mut pages = 1;
    let mut whole = true;
    while let Some(cursor) = list.next.take() {
        if pages == MAX_LIST_PAGES || list.videos.as_ref().map_or(0, Vec::len) >= MAX_LISTED {
            whole = false;
            break;
        }
        if waiting() {
            return Ok(None);
        }
        let page = budget.call(
            link,
            &Call::List(List {
                rev: None,
                cursor: Some(cursor),
            }),
        )?;
        let page: ListOk = serde_json::from_value(page).map_err(bad)?;
        pages += 1;
        list.videos
            .get_or_insert_with(Vec::new)
            .extend(page.videos.unwrap_or_default());
        list.next = page.next;
        list.truncated |= page.truncated;
    }
    if let Some(videos) = list.videos.as_mut().filter(|v| v.len() > MAX_LISTED) {
        videos.truncate(MAX_LISTED);
        whole = false;
    }
    list.truncated |= !whole;
    Ok(Some((serde_json::to_value(&list).map_err(bad)?, whole)))
}

/// Ask how each publish in `unread` that this node was sent went, once each, if it offers
/// `publish` (`offered`). What another node was sent stays as it is: this one knows nothing
/// of it, and `not_found` from it would say nothing. One that ended reaches the window as that publish's own answer, and is
/// forgotten. Only `not_found` (or a node without `publish`) says the node no longer holds
/// it: that one reaches the window as [`Msg::Unknown`], and is forgotten too. Any other is
/// asked about again: one still running ([`Msg::Running`]), one the node will not speak of
/// now (`unavailable` while it restarts, say), and one whose answer cannot be read. A publish
/// is never sent again.
fn recover(
    link: &mut dyn Link,
    budget: &mut Budget,
    offered: bool,
    unread: &mut Vec<Unread>,
    send: &dyn Fn(Msg) -> bool,
) -> Asked {
    let here = link.hello().node.clone();
    let mut i = 0;
    while i < unread.len() {
        if unread[i].node != here {
            i += 1;
            continue;
        }
        let outcome = if offered {
            let status = Call::PublishStatus(PublishStatus {
                attempt: unread[i].publish.attempt.clone(),
            });
            match budget.call(link, &status) {
                Ok(value) => match serde_json::from_value::<PublishStatusOk>(value) {
                    Ok(PublishStatusOk {
                        running: false,
                        a: Some(a),
                        relays: Some(relays),
                        ..
                    }) => Some(Ok(serde_json::json!({"a": a, "relays": relays}))),
                    Ok(PublishStatusOk {
                        running: false,
                        error: Some(code),
                        field,
                        ..
                    }) => {
                        let mut body = ErrorBody::new(code);
                        body.field = field;
                        Some(Err(Refusal::from(&Error::Node(body))))
                    }
                    Ok(PublishStatusOk { running: true, .. }) => {
                        if !send(Msg::Running(unread[i].publish.attempt.clone())) {
                            return Asked::Quit;
                        }
                        i += 1;
                        continue;
                    }
                    // Not one of the three forms: asked again.
                    _ => {
                        i += 1;
                        continue;
                    }
                },
                Err(Error::Node(e)) if e.code == ErrorCode::NotFound => None,
                Err(Error::Node(_)) => {
                    i += 1;
                    continue;
                }
                Err(e) => return Asked::Lost(e.to_string()),
            }
        } else {
            None
        };
        let call = Call::Publish(unread.remove(i).publish);
        let msg = match outcome {
            Some(result) => Msg::Answer {
                call,
                result,
                polled: false,
            },
            None => Msg::Unknown(call),
        };
        if !send(msg) {
            return Asked::Quit;
        }
    }
    Asked::Answered
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::fake::Fake;
    use crate::proto::{ListOk, Lookup, PublishOk, Remove, VideoRef};

    /// The worker's messages as a test reads them: in order, none lost. What came after the
    /// one waited for stays for the next wait.
    struct Inbox<'a> {
        worker: &'a Worker,
        kept: VecDeque<Msg>,
    }

    impl<'a> Inbox<'a> {
        fn new(worker: &'a Worker) -> Self {
            Self {
                worker,
                kept: VecDeque::new(),
            }
        }

        /// Every message up to and with the first that `want` takes.
        fn wait_for(&mut self, mut want: impl FnMut(&Msg) -> bool) -> Vec<Msg> {
            let until = Instant::now() + Duration::from_secs(10);
            let mut seen = Vec::new();
            loop {
                while let Some(m) = self.kept.pop_front() {
                    let done = want(&m);
                    seen.push(m);
                    if done {
                        return seen;
                    }
                }
                assert!(Instant::now() < until, "not seen: {seen:?}");
                self.kept.extend(self.worker.drain());
                if self.kept.is_empty() {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }

        /// The messages that arrived, and those kept from before.
        fn rest(&mut self) -> Vec<Msg> {
            self.kept.extend(self.worker.drain());
            self.kept.drain(..).collect()
        }
    }

    fn is_list(m: &Msg) -> bool {
        matches!(
            m,
            Msg::Answer {
                call: Call::List(_),
                ..
            }
        )
    }

    /// A connection to a [`Fake`] that also notes when each request came, and that can be
    /// made to refuse `settings.get`, lose itself on a method, or read pages slowly.
    struct Watched {
        link: Box<dyn Link>,
        log: Log,
        refuse_settings: Arc<Mutex<usize>>,
        /// `settings.get` answered with an empty object, after the refusals.
        blank_settings: Arc<Mutex<usize>>,
        lose_on: Option<&'static str>,
        lose_after: Option<&'static str>,
        leave: Option<&'static str>,
        during_pass: Interjection,
    }

    /// A request for the worker, sent as if from the window while the first page of the
    /// next pass is read, before its answer.
    type Interjection = Arc<Mutex<Option<(Sender<Cmd>, Cmd)>>>;

    /// How a [`Watched`] connection misbehaves.
    #[derive(Default)]
    struct Opts {
        /// `settings.get` is refused this many times first.
        refuse_settings: usize,
        /// Then answered with an empty object this many times.
        blank_settings: usize,
        /// The connection is lost on this method, before the node has it.
        lose_on: Option<&'static str>,
        /// The node takes this method and does not answer it in the time it had: it is at it
        /// still.
        leave: Option<&'static str>,
        /// The connection is lost on this method's answer: the node did it, and its answer
        /// never came.
        lose_after: Option<&'static str>,
        /// The connections that are refused, the first being 1.
        refused: &'static [usize],
        /// See [`Interjection`]; armed by the test.
        during_pass: Interjection,
    }

    impl Link for Watched {
        fn hello(&self) -> &HelloOk {
            self.link.hello()
        }

        fn call(&mut self, call: &Call) -> Result<Value, Error> {
            let name = match call {
                Call::List(l) if l.cursor.is_some() => "list page",
                call => call.method(),
            };
            self.log.lock().unwrap().push((name, Instant::now()));
            if self.lose_on == Some(call.method()) {
                return Err(Error::Io(std::io::ErrorKind::ConnectionReset.into()));
            }
            if name == "list"
                && let Some((window, cmd)) = self.during_pass.lock().unwrap().take()
            {
                window.send(cmd).unwrap();
            }
            if matches!(call, Call::SettingsGet) {
                let mut left = self.refuse_settings.lock().unwrap();
                if *left > 0 {
                    *left -= 1;
                    return Err(Error::Node(crate::proto::ErrorBody::new(
                        ErrorCode::Unavailable,
                    )));
                }
                let mut left = self.blank_settings.lock().unwrap();
                if *left > 0 {
                    *left -= 1;
                    return Ok(serde_json::json!({}));
                }
            }
            let answer = self.link.call(call);
            if self.leave == Some(call.method()) {
                return Err(Error::Unanswered);
            }
            if self.lose_after == Some(call.method()) {
                return Err(Error::Io(std::io::ErrorKind::TimedOut.into()));
            }
            answer
        }
    }

    type Log = Arc<Mutex<Vec<(&'static str, Instant)>>>;

    fn watched(
        fake: &Arc<Mutex<Fake>>,
        refuse_settings: usize,
        lose_on: Option<&'static str>,
    ) -> (Worker, Log) {
        watch(
            fake,
            Opts {
                refuse_settings,
                lose_on,
                ..Opts::default()
            },
        )
    }

    fn watch(fake: &Arc<Mutex<Fake>>, opts: Opts) -> (Worker, Log) {
        watch_in_turn(&[fake], opts)
    }

    /// As [`watch`], another node at each connection: those of `fakes` in turn, then the last.
    fn watch_in_turn(fakes: &[&Arc<Mutex<Fake>>], opts: Opts) -> (Worker, Log) {
        let log: Log = Arc::default();
        let refusals = Arc::new(Mutex::new(opts.refuse_settings));
        let blanks = Arc::new(Mutex::new(opts.blank_settings));
        let noted = log.clone();
        let shared: Vec<_> = fakes.iter().map(|f| Arc::clone(f)).collect();
        let mut tries = 0;
        let worker = Worker::spawn(
            Box::new(move || {
                tries += 1;
                if opts.refused.contains(&tries) {
                    return Err(Error::Place("no way in".into()));
                }
                Ok(Box::new(Watched {
                    link: Fake::connect(&shared[tries.min(shared.len()) - 1])?,
                    log: noted.clone(),
                    refuse_settings: refusals.clone(),
                    blank_settings: blanks.clone(),
                    lose_on: opts.lose_on,
                    lose_after: opts.lose_after,
                    leave: opts.leave,
                    during_pass: opts.during_pass.clone(),
                }) as Box<dyn Link>)
            }),
            || {},
        );
        (worker, log)
    }

    #[test]
    fn it_polls_what_the_node_offers_and_sends_what_it_is_asked() {
        let fake = Arc::new(Mutex::new(Fake::new().without(crate::proto::cap::SETTINGS)));
        let (worker, log) = watched(&fake, 0, None);
        let mut inbox = Inbox::new(&worker);
        let seen = inbox.wait_for(is_list);
        assert!(matches!(seen[0], Msg::Up(_)), "{seen:?}");
        let Some(Msg::Answer {
            result: Ok(v),
            polled: true,
            ..
        }) = seen.last()
        else {
            panic!("{seen:?}");
        };
        let list: ListOk = serde_json::from_value(v.clone()).unwrap();
        let a = list.videos.unwrap()[0].a.clone();

        worker.send(Call::Pause(VideoRef { a: a.clone() }));
        inbox.wait_for(|m| {
            matches!(
                m,
                Msg::Answer {
                    call: Call::Pause(_),
                    result: Ok(_),
                    polled: false
                }
            )
        });
        // A change brings the library with the revision it last had, as soon as a pass may
        // start: a second after the last, well before the next regular one.
        let seen = inbox.wait_for(is_list);
        let Some(Msg::Answer {
            call: Call::List(List { rev: Some(_), .. }),
            ..
        }) = seen.last()
        else {
            panic!("{seen:?}");
        };
        let lists: Vec<Instant> = log
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _)| *m == "list")
            .map(|(_, t)| *t)
            .collect();
        let gap = lists[1] - lists[0];
        assert!((PASS_EVERY..LIST_EVERY).contains(&gap), "{gap:?}");
        assert!(fake.lock().unwrap().video(&a).unwrap().paused);

        // A node without the settings capability is never asked for them.
        assert!(!fake.lock().unwrap().methods().contains(&"settings.get"));
    }

    #[test]
    fn changes_and_refreshes_close_together_share_one_pass_a_second_at_most() {
        let fake = Arc::new(Mutex::new(Fake::new()));
        let (worker, log) = watched(&fake, 0, None);
        let mut inbox = Inbox::new(&worker);
        inbox.wait_for(is_list);
        let a = fake.lock().unwrap().videos()[1].a.clone();
        for call in [
            Call::Pause(VideoRef { a: a.clone() }),
            Call::Resume(VideoRef { a: a.clone() }),
            Call::Pause(VideoRef { a }),
        ] {
            worker.send(call);
            worker.refresh();
        }
        // Wait out the next regular pass.
        std::thread::sleep(LIST_EVERY + PASS_EVERY / 2);
        let lists: Vec<Instant> = log
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _)| *m == "list")
            .map(|(_, t)| *t)
            .collect();
        assert!(lists.len() >= 2, "{lists:?}");
        for pair in lists.windows(2) {
            assert!(pair[1] - pair[0] >= PASS_EVERY, "{lists:?}");
        }
        // Three changes and three refreshes in a moment: one pass for all of them.
        assert!(lists[1] - lists[0] < LIST_EVERY, "{lists:?}");
        assert!(lists.len() <= 3, "{lists:?}");
        drop(inbox.rest());
    }

    #[test]
    fn a_refused_read_of_the_options_is_asked_again() {
        let fake = Arc::new(Mutex::new(Fake::new()));
        let (worker, log) = watched(&fake, 2, None);
        let mut inbox = Inbox::new(&worker);
        let refused = |m: &Msg| {
            matches!(
                m,
                Msg::Answer {
                    call: Call::SettingsGet,
                    result: Err(_),
                    polled: true
                }
            )
        };
        inbox.wait_for(refused);
        inbox.wait_for(refused);
        let seen = inbox.wait_for(|m| {
            matches!(
                m,
                Msg::Answer {
                    call: Call::SettingsGet,
                    ..
                }
            )
        });
        assert!(
            matches!(seen.last(), Some(Msg::Answer { result: Ok(_), .. })),
            "{seen:?}"
        );
        // After one second, then two.
        let asked: Vec<Instant> = log
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _)| *m == "settings.get")
            .map(|(_, t)| *t)
            .collect();
        assert_eq!(asked.len(), 3);
        assert!(asked[1] - asked[0] >= SETTINGS_RETRY);
        assert!(asked[2] - asked[1] >= SETTINGS_RETRY * 2);
    }

    #[test]
    fn a_node_without_a_library_hears_from_the_window_before_it_would_hang_up() {
        assert!(KEEP_EVERY < Duration::from_secs(crate::proto::IDLE_SECS));
        let every = Duration::from_millis(150);
        for (fake, again) in [(Fake::new().keyless(), true), (Fake::new(), false)] {
            let fake = Arc::new(Mutex::new(fake));
            let log = Log::default();
            let noted = log.clone();
            let worker = Worker::keeping(
                Box::new(move || {
                    Ok(Box::new(Watched {
                        link: Fake::connect(&fake)?,
                        log: noted.clone(),
                        refuse_settings: Arc::default(),
                        blank_settings: Arc::default(),
                        lose_on: None,
                        lose_after: None,
                        leave: None,
                        during_pass: Interjection::default(),
                    }) as Box<dyn Link>)
                }),
                || {},
                every,
            );
            let is_options = |m: &Msg| {
                matches!(
                    m,
                    Msg::Answer {
                        call: Call::SettingsGet,
                        ..
                    }
                )
            };
            let mut inbox = Inbox::new(&worker);
            inbox.wait_for(is_options);
            if again {
                inbox.wait_for(is_options);
                inbox.wait_for(is_options);
                assert!(times(&log, "list").is_empty() && times(&log, "status").is_empty());
                for pair in times(&log, "settings.get").windows(2) {
                    assert!(pair[1] - pair[0] >= every);
                }
            } else {
                // One that has a library is asked for that, and for its options once.
                std::thread::sleep(3 * every);
                assert_eq!(times(&log, "settings.get").len(), 1);
            }
        }
    }

    fn times(log: &Log, name: &str) -> Vec<Instant> {
        log.lock()
            .unwrap()
            .iter()
            .filter(|(m, _)| *m == name)
            .map(|(_, t)| *t)
            .collect()
    }

    #[test]
    fn options_that_cannot_be_read_are_asked_for_again_as_after_a_refusal() {
        let fake = Arc::new(Mutex::new(Fake::new()));
        let (worker, log) = watch(
            &fake,
            Opts {
                blank_settings: 2,
                ..Opts::default()
            },
        );
        let mut inbox = Inbox::new(&worker);
        let unreadable = |m: &Msg| {
            matches!(
                m,
                Msg::Answer {
                    call: Call::SettingsGet,
                    result: Err(Refusal { text, .. }),
                    polled: true
                } if text == "the node's answer could not be read"
            )
        };
        inbox.wait_for(unreadable);
        inbox.wait_for(unreadable);
        let seen = inbox.wait_for(|m| {
            matches!(
                m,
                Msg::Answer {
                    call: Call::SettingsGet,
                    ..
                }
            )
        });
        assert!(
            matches!(seen.last(), Some(Msg::Answer { result: Ok(_), .. })),
            "{seen:?}"
        );
        let asked = times(&log, "settings.get");
        assert_eq!(asked.len(), 3);
        assert!(asked[1] - asked[0] >= SETTINGS_RETRY);
        assert!(asked[2] - asked[1] >= SETTINGS_RETRY * 2);
    }

    #[test]
    fn a_pass_the_window_asks_for_keeps_the_interval_and_a_page_does_not_wait() {
        let fake = Arc::new(Mutex::new(Fake::new()));
        let (worker, log) = watched(&fake, 0, None);
        let mut inbox = Inbox::new(&worker);
        inbox.wait_for(is_list);
        worker.send(Call::List(List::default()));
        let asked = |m: &Msg| {
            matches!(
                m,
                Msg::Answer {
                    call: Call::List(_),
                    polled: false,
                    ..
                }
            )
        };
        inbox.wait_for(asked);
        let lists = times(&log, "list");
        assert!(lists[1] - lists[0] >= PASS_EVERY, "{lists:?}");
        // A page after a cursor belongs to a pass already started: it goes at once.
        worker.send(Call::List(List {
            rev: None,
            cursor: Some("2".into()),
        }));
        inbox.wait_for(asked);
        let pages = times(&log, "list page");
        assert_eq!(pages.len(), 1);
        let last = *times(&log, "list").last().unwrap();
        assert!(pages[0] - last < PASS_EVERY, "{:?}", pages[0] - last);
    }

    #[test]
    fn a_change_whose_answer_was_lost_is_reported_unknown_and_not_sent_again() {
        let fake = Arc::new(Mutex::new(Fake::new()));
        let (worker, log) = watched(&fake, 0, Some("remove"));
        let mut inbox = Inbox::new(&worker);
        inbox.wait_for(is_list);
        let remove = Call::Remove(Remove {
            a: fake.lock().unwrap().videos()[1].a.clone(),
            delete_files: false,
        });
        worker.send(remove.clone());
        let seen = inbox.wait_for(|m| matches!(m, Msg::Down(_)));
        let unknown = seen
            .iter()
            .position(|m| matches!(m, Msg::Unknown(c) if *c == remove))
            .unwrap_or_else(|| panic!("{seen:?}"));
        assert_eq!(unknown, seen.len() - 2, "before the Down: {seen:?}");
        inbox.wait_for(|m| matches!(m, Msg::Up(_)));
        inbox.wait_for(is_list);
        let removes = log
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _)| *m == "remove")
            .count();
        assert_eq!(removes, 1);
    }

    #[test]
    fn it_says_once_why_there_is_no_node_and_answers_at_once() {
        let tries = Arc::new(Mutex::new(0));
        let counted = tries.clone();
        let worker = Worker::spawn(
            Box::new(move || {
                *counted.lock().unwrap() += 1;
                Err(Error::Place("no node".into()))
            }),
            || {},
        );
        let mut inbox = Inbox::new(&worker);
        inbox.wait_for(|m| matches!(m, Msg::Down(why) if why == "no node"));
        worker.send(Call::Status);
        let seen = inbox.wait_for(|m| matches!(m, Msg::Answer { .. }));
        let Some(Msg::Answer { result: Err(r), .. }) = seen.last() else {
            panic!("{seen:?}");
        };
        assert_eq!(r.text, "not connected to a node");
        // An add never went out: it is handed back, to be sent once there is a node.
        let add = Call::Add(VideoRef { a: "x".into() });
        worker.send(add.clone());
        let seen = inbox.wait_for(|m| matches!(m, Msg::Unsent(_)));
        assert!(matches!(seen.as_slice(), [Msg::Unsent(call)] if *call == add));
        std::thread::sleep(RETRY + Duration::from_millis(300));
        assert!(*tries.lock().unwrap() >= 2);
        assert!(
            inbox.rest().iter().all(|m| !matches!(m, Msg::Down(_))),
            "said twice"
        );
    }

    #[test]
    fn a_library_in_pages_reaches_the_window_as_one_list() {
        let fake = Arc::new(Mutex::new(Fake::new().paging(1)));
        let held = fake.lock().unwrap().videos().len();
        assert!(held >= 2, "too few videos to page");
        let shared = fake.clone();
        let worker = Worker::spawn(Box::new(move || Fake::connect(&shared)), || {});
        let seen = Inbox::new(&worker).wait_for(is_list);
        let Some(Msg::Answer { result: Ok(v), .. }) = seen.last() else {
            panic!("{seen:?}");
        };
        let list: ListOk = serde_json::from_value(v.clone()).unwrap();
        let got: Vec<_> = list.videos.unwrap().into_iter().map(|v| v.a).collect();
        let want: Vec<_> = fake
            .lock()
            .unwrap()
            .videos()
            .iter()
            .map(|v| v.a.clone())
            .collect();
        assert_eq!(got, want);
        assert_eq!((list.next, list.truncated), (None, false));
    }

    fn video(id: String) -> Value {
        serde_json::json!({"a": id, "title": "", "state": "seeding", "paused": false,
            "reasons": [], "size": 0, "held": 0, "received": 0, "seeders": 0, "added_at": 0})
    }

    /// A node that always says there is one more page, of `.2` videos.
    struct Endless(HelloOk, usize, usize);

    impl Link for Endless {
        fn hello(&self) -> &HelloOk {
            &self.0
        }

        fn call(&mut self, _: &Call) -> Result<Value, Error> {
            self.1 += 1;
            let videos: Vec<Value> = (0..self.2)
                .map(|i| video(format!("v{}-{i}", self.1)))
                .collect();
            Ok(serde_json::json!({"rev": 1, "videos": videos, "next": "more"}))
        }
    }

    fn read_from(node: &mut dyn Link) -> (ListOk, bool) {
        let (v, whole) = fetch(
            node,
            &mut Budget::new(),
            &Call::List(List::default()),
            &mut || false,
        )
        .unwrap()
        .unwrap();
        (serde_json::from_value(v).unwrap(), whole)
    }

    #[test]
    fn a_node_that_pages_forever_is_read_for_so_many_pages_and_no_more() {
        let mut node = Endless(HelloOk::default(), 0, 0);
        let (list, whole) = read_from(&mut node);
        assert_eq!(node.1, MAX_LIST_PAGES);
        assert!(list.truncated && !whole);
        assert_eq!(list.next, None);
    }

    #[test]
    fn a_pass_stops_at_the_most_videos_a_list_holds() {
        let mut node = Endless(HelloOk::default(), 0, 100);
        let (list, whole) = read_from(&mut node);
        assert_eq!(list.videos.map(|v| v.len()), Some(MAX_LISTED));
        assert_eq!(node.1, MAX_LISTED / 100);
        assert!(list.truncated && !whole);
    }

    #[test]
    fn a_list_read_only_in_part_keeps_no_revision() {
        let mut node = Endless(HelloOk::default(), 0, 0);
        let mut rev = Some(7);
        let asked = ask(
            &mut node,
            &mut Budget::new(),
            Call::List(List::default()),
            true,
            &mut rev,
            &|_| true,
            &mut || false,
        );
        assert!(matches!(asked, Asked::Answered));
        assert_eq!(rev, None);
    }

    /// A node that answers every request with `.1`.
    struct Says(HelloOk, Value);

    impl Link for Says {
        fn hello(&self) -> &HelloOk {
            &self.0
        }

        fn call(&mut self, _: &Call) -> Result<Value, Error> {
            Ok(self.1.clone())
        }
    }

    fn one_page(videos: usize) -> Says {
        let videos: Vec<Value> = (0..videos).map(|i| video(format!("v{i}"))).collect();
        Says(
            HelloOk::default(),
            serde_json::json!({"rev": 7, "videos": videos}),
        )
    }

    #[test]
    fn one_page_is_held_to_the_same_limit_as_many() {
        // Over the limit in one page: cut, said so, and its revision not kept.
        let (list, whole) = read_from(&mut one_page(MAX_LISTED + 1));
        assert_eq!(list.videos.map(|v| v.len()), Some(MAX_LISTED));
        assert!(list.truncated && !whole);
        let mut rev = None;
        let mut node = one_page(MAX_LISTED + 1);
        let call = Call::List(List::default());
        ask(
            &mut node,
            &mut Budget::new(),
            call.clone(),
            true,
            &mut rev,
            &|_| true,
            &mut || false,
        );
        assert_eq!(rev, None);
        // Exactly the limit, with nothing after it: whole.
        let (list, whole) = read_from(&mut one_page(MAX_LISTED));
        assert_eq!(list.videos.map(|v| v.len()), Some(MAX_LISTED));
        assert!(!list.truncated && whole);
        let mut node = one_page(MAX_LISTED);
        ask(
            &mut node,
            &mut Budget::new(),
            call,
            true,
            &mut rev,
            &|_| true,
            &mut || false,
        );
        assert_eq!(rev, Some(7));
    }

    #[test]
    fn a_list_that_is_not_one_keeps_no_revision_and_an_unchanged_one_does() {
        let call = Call::List(List::default());
        let mut rev = None;
        let mut node = Says(
            HelloOk::default(),
            serde_json::json!({"rev": 7, "videos": "not a list"}),
        );
        let asked = ask(
            &mut node,
            &mut Budget::new(),
            call.clone(),
            true,
            &mut rev,
            &|_| true,
            &mut || false,
        );
        assert!(matches!(asked, Asked::Lost(ref why) if why.contains("list")));
        assert_eq!(rev, None);
        let at = |rev| Call::List(List { rev, cursor: None });
        let unchanged = || {
            Says(
                HelloOk::default(),
                serde_json::json!({"rev": 7, "unchanged": true}),
            )
        };
        // `unchanged` to a request that named no revision: none is kept, so the next pass
        // reads the whole list rather than being told again that nothing changed.
        ask(
            &mut unchanged(),
            &mut Budget::new(),
            at(None),
            true,
            &mut rev,
            &|_| true,
            &mut || false,
        );
        assert_eq!(rev, None);
        // A whole list, then `unchanged` to the revision it had: kept.
        let mut whole = Says(
            HelloOk::default(),
            serde_json::json!({"rev": 7, "videos": []}),
        );
        ask(
            &mut whole,
            &mut Budget::new(),
            at(None),
            true,
            &mut rev,
            &|_| true,
            &mut || false,
        );
        assert_eq!(rev, Some(7));
        let sent = Mutex::new(Vec::new());
        let asked = ask(
            &mut unchanged(),
            &mut Budget::new(),
            at(rev),
            true,
            &mut rev,
            &|m| {
                sent.lock().unwrap().push(m);
                true
            },
            &mut || false,
        );
        assert!(matches!(asked, Asked::Answered));
        assert_eq!(rev, Some(7));
        // `unchanged` to another revision than the one asked about: none is kept.
        let mut other = None;
        ask(
            &mut unchanged(),
            &mut Budget::new(),
            at(Some(5)),
            true,
            &mut other,
            &|_| true,
            &mut || false,
        );
        assert_eq!(other, None);
        // Nor by a list read from a cursor, part way through.
        let from_cursor = Call::List(List {
            rev: None,
            cursor: Some("40".into()),
        });
        ask(
            &mut whole,
            &mut Budget::new(),
            from_cursor,
            true,
            &mut other,
            &|_| true,
            &mut || false,
        );
        assert_eq!(other, None);
        let sent = sent.into_inner().unwrap();
        let Some(Msg::Answer { result: Ok(v), .. }) = sent.first() else {
            panic!("{sent:?}");
        };
        let list: ListOk = serde_json::from_value(v.clone()).unwrap();
        assert!(list.unchanged && list.videos.is_none());
    }

    /// A node that pages `.1` videos in pages of 40, and refuses a request past
    /// [`MAX_PER_SEC`] in any second, counting `hello`.
    struct Strict {
        hello: HelloOk,
        videos: usize,
        took: VecDeque<Instant>,
        refused: usize,
    }

    impl Link for Strict {
        fn hello(&self) -> &HelloOk {
            &self.hello
        }

        fn call(&mut self, call: &Call) -> Result<Value, Error> {
            let now = Instant::now();
            while self
                .took
                .front()
                .is_some_and(|t| now.duration_since(*t) >= Duration::from_secs(1))
            {
                self.took.pop_front();
            }
            self.took.push_back(now);
            if self.took.len() > MAX_PER_SEC as usize {
                self.refused += 1;
                return Err(Error::Node(crate::proto::ErrorBody::new(
                    ErrorCode::RateLimited,
                )));
            }
            let l = match call {
                Call::List(l) => l,
                // A readable answer: one without `settings` now counts as a refusal.
                Call::SettingsGet => return Ok(serde_json::json!({"settings": {}})),
                _ => return Ok(serde_json::json!({})),
            };
            let start: usize = l.cursor.as_deref().map_or(0, |c| c.parse().unwrap());
            let end = (start + 40).min(self.videos);
            let videos: Vec<Value> = (start..end).map(|i| video(format!("v{i}"))).collect();
            let mut page = serde_json::json!({"rev": 3, "videos": videos});
            if end < self.videos {
                page["next"] = end.to_string().into();
            }
            Ok(page)
        }
    }

    #[test]
    fn a_long_list_and_the_polls_beside_it_keep_to_the_connection_s_budget() {
        let mut node = Strict {
            hello: HelloOk::default(),
            videos: 900,
            took: VecDeque::from([Instant::now()]),
            refused: 0,
        };
        let mut budget = Budget::new();
        let mut rev = None;
        for call in [Call::SettingsGet, Call::Status] {
            assert!(matches!(
                ask(
                    &mut node,
                    &mut budget,
                    call,
                    true,
                    &mut rev,
                    &|_| true,
                    &mut || false
                ),
                Asked::Answered
            ));
        }
        // 23 pages, two passes of them, and a request from the window between.
        for _ in 0..2 {
            let (v, whole) = fetch(
                &mut node,
                &mut budget,
                &Call::List(List::default()),
                &mut || false,
            )
            .unwrap()
            .unwrap();
            let list: ListOk = serde_json::from_value(v).unwrap();
            assert_eq!(list.videos.map(|v| v.len()), Some(900));
            assert!(whole && !list.truncated);
            assert!(matches!(
                ask(
                    &mut node,
                    &mut budget,
                    Call::Status,
                    false,
                    &mut rev,
                    &|_| true,
                    &mut || false
                ),
                Asked::Answered
            ));
        }
        assert_eq!(node.refused, 0);
    }

    #[test]
    fn unchanged_keeps_a_revision_only_when_it_is_the_one_the_window_shows() {
        let at = |rev| Call::List(List { rev, cursor: None });
        let unchanged = |rev: u64| {
            Says(
                HelloOk::default(),
                serde_json::json!({"rev": rev, "unchanged": true}),
            )
        };
        let asked = |node: &mut Says, call: Call, rev: &mut Option<u64>| {
            ask(
                node,
                &mut Budget::new(),
                call,
                false,
                rev,
                &|_| true,
                &mut || false,
            )
        };
        // The window was given revision 7 whole, and itself asks about 9: the node has
        // nothing new since 9, but the window has 7's rows, so no revision is kept and the
        // next pass reads the whole list.
        let mut rev = Some(7);
        asked(&mut unchanged(9), at(Some(9)), &mut rev);
        assert_eq!(rev, None);
        // Nor when the window was given none.
        asked(&mut unchanged(9), at(Some(9)), &mut rev);
        assert_eq!(rev, None);
        // About the revision the window shows: kept.
        let mut rev = Some(7);
        asked(&mut unchanged(7), at(Some(7)), &mut rev);
        assert_eq!(rev, Some(7));
    }

    #[test]
    fn a_pass_stopped_for_the_window_shows_nothing_and_keeps_no_revision() {
        let mut node = Endless(HelloOk::default(), 0, 1);
        let mut rev = Some(7);
        let sent = Mutex::new(0);
        let asked = ask(
            &mut node,
            &mut Budget::new(),
            Call::List(List::default()),
            true,
            &mut rev,
            &|_| {
                *sent.lock().unwrap() += 1;
                true
            },
            &mut || true,
        );
        assert!(matches!(asked, Asked::Interrupted(Call::List(_))));
        // One page read, nothing handed on, no revision.
        assert_eq!((node.1, *sent.lock().unwrap(), rev), (1, 0, None));
    }

    #[test]
    fn a_request_from_the_window_waits_for_one_page_of_a_pass_not_all_of_it() {
        let fake = Arc::new(Mutex::new(Fake::new().paging(1)));
        let pages = fake.lock().unwrap().videos().len() - 1;
        assert!(pages >= 3, "too few videos to page");
        let during_pass = Interjection::default();
        let (worker, log) = watch(
            &fake,
            Opts {
                during_pass: during_pass.clone(),
                ..Opts::default()
            },
        );
        let mut inbox = Inbox::new(&worker);
        inbox.wait_for(is_list);
        // A change the worker did not make: the next pass is not `unchanged`, it reads every
        // page.
        let first = fake.lock().unwrap().videos()[0].a.clone();
        fake.lock()
            .unwrap()
            .answer(&Call::Resume(VideoRef { a: first }))
            .unwrap();
        // The window asks for something while the next pass's first page is read: it is
        // waiting before any page after it, however fast or slow the machine.
        let a = fake.lock().unwrap().videos()[1].a.clone();
        let pause = Cmd::Do {
            call: Call::Pause(VideoRef { a }),
            node: worker.node.borrow().clone(),
        };
        *during_pass.lock().unwrap() = Some((worker.tx.clone(), pause));
        let seen = inbox.wait_for(|m| {
            matches!(
                m,
                Msg::Answer {
                    call: Call::Pause(_),
                    ..
                }
            )
        });
        // The pass stopped for it after its first page, and none of it reached the window.
        assert!(during_pass.lock().unwrap().is_none(), "not sent");
        assert!(!seen.iter().any(is_list), "{seen:?}");
        let names: Vec<&str> = log.lock().unwrap().iter().map(|(n, _)| *n).collect();
        let second = names
            .iter()
            .enumerate()
            .filter(|(_, n)| **n == "list")
            .nth(1)
            .unwrap()
            .0;
        let pause = names.iter().position(|n| *n == "pause").unwrap();
        let read = names[second..pause]
            .iter()
            .filter(|n| **n == "list page")
            .count();
        assert_eq!(read, 0, "{names:?}");
        // Then the pass is read again from the start, whole, with no revision kept from it.
        let seen = inbox.wait_for(is_list);
        let Some(Msg::Answer {
            call:
                Call::List(List {
                    rev: None,
                    cursor: None,
                }),
            result: Ok(v),
            polled: true,
        }) = seen.last()
        else {
            panic!("{seen:?}");
        };
        let list: ListOk = serde_json::from_value(v.clone()).unwrap();
        let videos = list.videos.unwrap();
        assert_eq!(videos.len(), pages + 1);
        assert!(videos[1].paused && !list.truncated);
    }

    fn publish_under(key: &str) -> Publish {
        Publish {
            attempt: "5".repeat(crate::proto::ATTEMPT_HEX),
            package: "/srv/package".into(),
            key: key.into(),
            title: "t".into(),
            description: None,
            alt: None,
            tags: Vec::new(),
        }
    }

    /// The attempts the node said it was at, in order.
    fn running(seen: &[Msg]) -> Vec<String> {
        seen.iter()
            .filter_map(|m| match m {
                Msg::Running(attempt) => Some(attempt.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_publish_whose_answer_was_lost_is_read_back_by_its_attempt_and_never_sent_again() {
        let fake = Arc::new(Mutex::new(Fake::new().publishing_for(2)));
        let made = fake.lock().unwrap().answer(&Call::KeyCreate).unwrap();
        let npub = serde_json::from_value::<crate::proto::KeyCreateOk>(made)
            .unwrap()
            .npub;
        let (worker, log) = watch(
            &fake,
            Opts {
                lose_after: Some("publish"),
                ..Opts::default()
            },
        );
        let mut inbox = Inbox::new(&worker);
        inbox.wait_for(is_list);
        let publish = Call::Publish(publish_under(&npub));
        worker.send(publish.clone());
        let seen = inbox.wait_for(|m| {
            matches!(
                m,
                Msg::Answer {
                    call: Call::Publish(_),
                    ..
                }
            )
        });
        // Not said to be unknown: it was read back, once connected again.
        assert!(
            !seen.iter().any(|m| matches!(m, Msg::Unknown(_))),
            "{seen:?}"
        );
        assert!(seen.iter().any(|m| matches!(m, Msg::Down(_))), "{seen:?}");
        let Some(Msg::Answer {
            call,
            result: Ok(v),
            polled: false,
        }) = seen.last()
        else {
            panic!("{seen:?}");
        };
        assert_eq!(*call, publish);
        let done: PublishOk = serde_json::from_value(v.clone()).unwrap();
        assert!(
            done.a.ends_with(":published") && done.relays == 1,
            "{done:?}"
        );
        assert_eq!(times(&log, "publish").len(), 1);
        // Running, running, then how it went: a second apart at least.
        let asked = times(&log, "publish.status");
        assert_eq!(asked.len(), 3, "{asked:?}");
        for pair in asked.windows(2) {
            assert!(pair[1] - pair[0] >= PUBLISH_STATUS_EVERY, "{asked:?}");
        }
    }

    #[test]
    fn a_publish_the_node_is_still_at_is_left_to_it_and_the_rest_goes_on() {
        let fake = Arc::new(Mutex::new(Fake::new().publishing_for(2)));
        let made = fake.lock().unwrap().answer(&Call::KeyCreate).unwrap();
        let npub = serde_json::from_value::<crate::proto::KeyCreateOk>(made)
            .unwrap()
            .npub;
        let a = fake.lock().unwrap().videos()[1].a.clone();
        let (worker, log) = watch(
            &fake,
            Opts {
                leave: Some("publish"),
                ..Opts::default()
            },
        );
        let mut inbox = Inbox::new(&worker);
        inbox.wait_for(is_list);
        let publish = Call::Publish(publish_under(&npub));
        worker.send(publish.clone());
        // Asked for while the node is at the publish, and answered before that is done.
        worker.send(Call::Pause(VideoRef { a }));
        let seen = inbox.wait_for(|m| {
            matches!(
                m,
                Msg::Answer {
                    call: Call::Publish(_),
                    ..
                }
            )
        });
        let at = |want: &dyn Fn(&Msg) -> bool| seen.iter().position(want);
        let up = at(&|m| matches!(m, Msg::Up(_))).expect("a new connection");
        let paused = at(&|m| {
            matches!(
                m,
                Msg::Answer {
                    call: Call::Pause(_),
                    result: Ok(_),
                    ..
                }
            )
        })
        .expect("the pause answered");
        let listed = at(&is_list).expect("the library read");
        assert!(up < paused && up < listed, "{seen:?}");
        // Told each time the node says that it is at it, and not before it has.
        assert_eq!(running(&seen), vec![publish_under("").attempt; 2]);
        let first = at(&|m| matches!(m, Msg::Running(_))).unwrap();
        assert!(up < first, "{seen:?}");
        // The window is never told that a connection was lost, nor that a request was.
        assert!(
            !seen
                .iter()
                .any(|m| matches!(m, Msg::Down(_) | Msg::Unknown(_))),
            "{seen:?}"
        );
        let Some(Msg::Answer {
            call,
            result: Ok(_),
            ..
        }) = seen.last()
        else {
            panic!("{seen:?}");
        };
        assert_eq!(*call, publish);
        // Sent once, then asked about: running, running, how it went, a second apart at least.
        let sent = times(&log, "publish");
        assert_eq!(sent.len(), 1);
        let asked = times(&log, "publish.status");
        assert_eq!(asked.len(), 3, "{asked:?}");
        for pair in [sent, asked].concat().windows(2) {
            assert!(pair[1] - pair[0] >= PUBLISH_STATUS_EVERY, "{pair:?}");
        }
    }

    #[test]
    fn no_way_back_after_a_publish_was_left_is_told_in_the_words_of_an_earlier_loss_too() {
        let fake = Arc::new(Mutex::new(Fake::new().publishing_for(1)));
        let made = fake.lock().unwrap().answer(&Call::KeyCreate).unwrap();
        let npub = serde_json::from_value::<crate::proto::KeyCreateOk>(made)
            .unwrap()
            .npub;
        let (worker, _) = watch(
            &fake,
            Opts {
                leave: Some("publish"),
                refused: &[1, 3],
                ..Opts::default()
            },
        );
        let told = |seen: &[Msg]| -> Vec<String> {
            seen.iter()
                .filter_map(|m| match m {
                    Msg::Up(_) => Some("up".into()),
                    Msg::Down(why) => Some(why.clone()),
                    _ => None,
                })
                .collect()
        };
        let mut inbox = Inbox::new(&worker);
        assert_eq!(told(&inbox.wait_for(is_list)), ["no way in", "up"]);
        worker.send(Call::Publish(publish_under(&npub)));
        let seen = inbox.wait_for(|m| {
            matches!(
                m,
                Msg::Answer {
                    call: Call::Publish(_),
                    ..
                }
            )
        });
        assert_eq!(told(&seen), ["no way in", "up"], "{seen:?}");
        assert_eq!(running(&seen).len(), 1, "{seen:?}");
    }

    #[test]
    fn a_publish_the_node_does_not_hold_is_said_to_be_unknown_once_asked() {
        let fake = Arc::new(Mutex::new(Fake::new()));
        // Lost before the node had it: it holds no outcome to read back.
        let (worker, log) = watch(
            &fake,
            Opts {
                lose_on: Some("publish"),
                ..Opts::default()
            },
        );
        let mut inbox = Inbox::new(&worker);
        inbox.wait_for(is_list);
        let publish = Call::Publish(publish_under(
            "npub14w46h2at4w46h2at4w46h2at4w46h2at4w46h2at4w46h2at4w4scf6zts",
        ));
        worker.send(publish.clone());
        let seen = inbox.wait_for(|m| matches!(m, Msg::Unknown(_)));
        assert!(matches!(seen.last(), Some(Msg::Unknown(c)) if *c == publish));
        // Said once the node was asked, on the next connection, not when the answer was lost.
        let down = seen.iter().position(|m| matches!(m, Msg::Down(_))).unwrap();
        let up = seen.iter().rposition(|m| matches!(m, Msg::Up(_))).unwrap();
        assert!(down < up && up < seen.len() - 1, "{seen:?}");
        assert_eq!(times(&log, "publish").len(), 1);
        assert_eq!(times(&log, "publish.status").len(), 1);
    }

    /// A node that answers each request with the next of `.1`, and is asked no more.
    struct Script(HelloOk, VecDeque<Result<Value, Error>>);

    impl Link for Script {
        fn hello(&self) -> &HelloOk {
            &self.0
        }

        fn call(&mut self, _: &Call) -> Result<Value, Error> {
            self.1.pop_front().expect("asked once too often")
        }
    }

    #[test]
    fn a_lost_publish_ends_only_with_how_it_went_or_not_found() {
        let refused = |code| Err(Error::Node(crate::proto::ErrorBody::new(code)));
        let a = "38504:ab:nfx:testnet:1:published";
        let mut node = Script(
            HelloOk::default(),
            VecDeque::from([
                // The node restarting, then an answer of none of the three forms, then
                // still running: each is asked about again.
                refused(ErrorCode::Unavailable),
                Ok(serde_json::json!({"running": true, "a": a})),
                Ok(serde_json::json!({"running": true})),
                Ok(serde_json::json!({"running": false, "a": a, "relays": 2})),
                refused(ErrorCode::NotFound),
            ]),
        );
        let publish =
            publish_under("npub14w46h2at4w46h2at4w46h2at4w46h2at4w46h2at4w46h2at4w4scf6zts");
        let sent = Mutex::new(Vec::new());
        let send = |m: Msg| {
            sent.lock().unwrap().push(m);
            true
        };
        let unread = || Unread {
            publish: publish.clone(),
            node: None,
        };
        let mut lost = vec![unread()];
        for runs in [false, false, true] {
            let asked = recover(&mut node, &mut Budget::new(), true, &mut lost, &send);
            assert!(matches!(asked, Asked::Answered));
            assert!(matches!(lost.as_slice(), [u] if u.publish == publish));
            // The window hears of it only when the node says that it is at it.
            let told = std::mem::take(&mut *sent.lock().unwrap());
            assert_eq!(
                (told.len(), running(&told).len()),
                (runs.into(), runs.into())
            );
        }
        // How it went: the publish's own answer, and it is forgotten.
        recover(&mut node, &mut Budget::new(), true, &mut lost, &send);
        assert!(lost.is_empty());
        let answered = std::mem::take(&mut *sent.lock().unwrap());
        let [
            Msg::Answer {
                call: Call::Publish(p),
                result: Ok(v),
                polled: false,
            },
        ] = answered.as_slice()
        else {
            panic!("{answered:?}");
        };
        assert_eq!(*p, publish);
        let done: PublishOk = serde_json::from_value(v.clone()).unwrap();
        assert_eq!((done.a.as_str(), done.relays), (a, 2));
        // `not_found`: not known, and forgotten.
        lost.push(unread());
        recover(&mut node, &mut Budget::new(), true, &mut lost, &send);
        assert!(lost.is_empty());
        let unknown = std::mem::take(&mut *sent.lock().unwrap());
        assert!(
            matches!(unknown.as_slice(), [Msg::Unknown(Call::Publish(p))] if *p == publish),
            "{unknown:?}"
        );
        // A node without `publish` is asked nothing: not known at once.
        lost.push(unread());
        recover(&mut node, &mut Budget::new(), false, &mut lost, &send);
        assert!(lost.is_empty() && node.1.is_empty());
        assert!(matches!(
            sent.lock().unwrap().as_slice(),
            [Msg::Unknown(Call::Publish(_))]
        ));
    }

    /// A made-up node that holds the creator key it names, and is at a publish for the first
    /// `asks` it is asked how that went.
    fn with_key(asks: usize) -> (Arc<Mutex<Fake>>, String) {
        let mut fake = Fake::new().publishing_for(asks);
        let made = fake.answer(&Call::KeyCreate).unwrap();
        let made: crate::proto::KeyCreateOk = serde_json::from_value(made).unwrap();
        (Arc::new(Mutex::new(fake)), made.npub)
    }

    /// How often `fake` was asked for `method`.
    fn asked(fake: &Arc<Mutex<Fake>>, method: &str) -> usize {
        let fake = fake.lock().unwrap();
        fake.methods().iter().filter(|m| **m == method).count()
    }

    #[test]
    fn a_change_meant_for_one_node_is_not_sent_to_another_that_answers_next() {
        let (one, npub) = with_key(9);
        let other = Arc::new(Mutex::new(Fake::new()));
        let (worker, _) = watch_in_turn(
            &[&one, &other],
            Opts {
                leave: Some("publish"),
                ..Opts::default()
            },
        );
        let mut inbox = Inbox::new(&worker);
        inbox.wait_for(is_list);
        // Asked for while the first is shown. It is at the publish, so the worker connects
        // again before it sends the rest, and the other answers.
        worker.send(Call::Publish(publish_under(&npub)));
        let a = other.lock().unwrap().videos()[1].a.clone();
        let v = || VideoRef { a: a.clone() };
        let changes = [
            Call::Pause(v()),
            Call::Resume(v()),
            Call::Add(v()),
            Call::Remove(Remove {
                a: a.clone(),
                delete_files: true,
            }),
            Call::KeyCreate,
            Call::Lookup(Lookup {
                npub: npub.clone(),
                namespace: "nfx:testnet:1".into(),
                cursor: None,
            }),
            Call::Publish(Publish {
                attempt: "6".repeat(crate::proto::ATTEMPT_HEX),
                ..publish_under(&npub)
            }),
            Call::Shutdown,
            Call::SettingsSet(Default::default()),
        ];
        for call in &changes {
            worker.send(call.clone());
        }
        // The last is a save: the options are read again after it, as after any.
        let is_save = |m: &Msg| {
            matches!(
                m,
                Msg::Answer {
                    call: Call::SettingsSet(_),
                    ..
                }
            )
        };
        let seen = inbox.wait_for(is_save);
        inbox.wait_for(|m| {
            matches!(
                m,
                Msg::Answer {
                    call: Call::SettingsGet,
                    ..
                }
            )
        });
        let told: Vec<&Call> = seen
            .iter()
            .filter_map(|m| match m {
                Msg::Answer {
                    call,
                    result: Err(why),
                    polled: false,
                } if why.code.is_none() && why.text.starts_with("another node answers") => {
                    Some(call)
                }
                _ => None,
            })
            .collect();
        assert_eq!(told, changes.iter().collect::<Vec<_>>(), "{seen:?}");
        for call in &changes {
            assert_eq!(asked(&other, call.method()), 0, "{}", call.method());
        }
        // What else only reads is asked of the one that answers, and so is a change asked for
        // once the window shows that one.
        worker.send(Call::Keys);
        worker.send(Call::Pause(v()));
        inbox.wait_for(|m| {
            matches!(
                m,
                Msg::Answer {
                    call: Call::Pause(_),
                    result: Ok(_),
                    ..
                }
            )
        });
        assert_eq!((asked(&other, "keys"), asked(&other, "pause")), (1, 1));
        assert_eq!((asked(&one, "publish"), asked(&one, "pause")), (1, 0));
    }

    #[test]
    fn a_node_is_the_same_by_its_key_or_by_the_connection() {
        let which = |key: Option<&str>, connection| Which {
            key: key.map(str::to_owned),
            connection,
        };
        assert!(which(Some("a"), 1).is(&which(Some("a"), 2)));
        assert!(which(None, 2).is(&which(None, 2)));
        for (one, other) in [
            (which(Some("a"), 1), which(Some("b"), 1)),
            (which(Some("a"), 1), which(None, 1)),
            (which(None, 1), which(None, 2)),
            // Asked for before any node was shown.
            (Which::default(), which(None, 1)),
            (Which::default(), which(Some("a"), 1)),
        ] {
            assert!(!one.is(&other) && !other.is(&one), "{one:?} {other:?}");
        }
    }

    #[test]
    fn a_change_for_a_node_without_a_key_goes_out_on_the_connection_it_was_asked_on_or_not_at_all()
    {
        let fake = Arc::new(Mutex::new(Fake::new().keyless()));
        let shared = Arc::clone(&fake);
        // The thread says each time that it connects, and waits until it may.
        let (at, connecting) = mpsc::channel();
        let (may, wait) = mpsc::channel::<()>();
        let worker = Worker::keeping(
            Box::new(move || {
                let _ = at.send(());
                let _ = wait.recv();
                Fake::connect(&shared)
            }),
            || {},
            // Soon enough to find the connection lost.
            Duration::from_millis(150),
        );
        let mut inbox = Inbox::new(&worker);
        let connects = || {
            connecting.recv_timeout(Duration::from_secs(10)).unwrap();
        };
        let save = || worker.send(Call::SettingsSet(Default::default()));
        let is_save = |m: &Msg| {
            matches!(
                m,
                Msg::Answer {
                    call: Call::SettingsSet(_),
                    ..
                }
            )
        };
        let refused = |seen: &[Msg]| match seen.last() {
            Some(Msg::Answer { result, .. }) => result.as_ref().err().map(|r| r.text.clone()),
            other => panic!("{other:?}"),
        };
        connects();
        may.send(()).unwrap();
        inbox.wait_for(|m| matches!(m, Msg::Up(_)));
        save();
        assert_eq!(refused(&inbox.wait_for(is_save)), None);
        // Lost, and asked for once the thread is on its way to whichever answers next.
        fake.lock().unwrap().go_away();
        inbox.wait_for(|m| matches!(m, Msg::Down(_)));
        connects();
        save();
        fake.lock().unwrap().come_back();
        may.send(()).unwrap();
        let why = refused(&inbox.wait_for(is_save)).expect("not sent");
        assert!(why.contains("does not say whether it is the same"), "{why}");
        assert_eq!(asked(&fake, "settings.set"), 1);
        // Asked for again, now that the window shows this one.
        save();
        assert_eq!(refused(&inbox.wait_for(is_save)), None);
        assert_eq!(asked(&fake, "settings.set"), 2);
    }

    #[test]
    fn how_a_publish_went_is_asked_only_of_the_node_that_was_sent_it() {
        let (one, npub) = with_key(1);
        let other = Arc::new(Mutex::new(Fake::new()));
        let (worker, _) = watch_in_turn(
            &[&one, &other, &one],
            Opts {
                leave: Some("publish"),
                ..Opts::default()
            },
        );
        let mut inbox = Inbox::new(&worker);
        inbox.wait_for(is_list);
        let publish = Call::Publish(publish_under(&npub));
        worker.send(publish.clone());
        // Two passes of the other's library are further apart than two asks for an outcome.
        const { assert!(LIST_EVERY.as_millis() > PUBLISH_STATUS_EVERY.as_millis()) };
        inbox.wait_for(|m| matches!(m, Msg::Up(_)));
        let mut seen = inbox.wait_for(is_list);
        seen.extend(inbox.wait_for(is_list));
        assert_eq!(asked(&other, "publish.status"), 0);
        // The first again: it is still at it, then done.
        other.lock().unwrap().go_away();
        seen.extend(inbox.wait_for(|m| {
            matches!(
                m,
                Msg::Answer {
                    call: Call::Publish(_),
                    ..
                }
            )
        }));
        assert!(
            !seen.iter().any(|m| matches!(m, Msg::Unknown(_))),
            "{seen:?}"
        );
        assert_eq!(running(&seen).len(), 1, "{seen:?}");
        let Some(Msg::Answer {
            call,
            result: Ok(_),
            ..
        }) = seen.last()
        else {
            panic!("{seen:?}");
        };
        assert_eq!(*call, publish);
        assert_eq!((asked(&one, "publish"), asked(&other, "publish")), (1, 0));
    }

    #[test]
    fn a_lost_connection_is_reported_and_made_again() {
        let fake = Arc::new(Mutex::new(Fake::new()));
        let shared = fake.clone();
        let worker = Worker::spawn(Box::new(move || Fake::connect(&shared)), || {});
        let mut inbox = Inbox::new(&worker);
        inbox.wait_for(|m| matches!(m, Msg::Up(_)));
        fake.lock().unwrap().go_away();
        inbox.wait_for(|m| matches!(m, Msg::Down(_)));
        fake.lock().unwrap().come_back();
        inbox.wait_for(|m| matches!(m, Msg::Up(_)));
    }
}
