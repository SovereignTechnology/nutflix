//! The thread that talks to the node, so the window never waits on a socket.
//!
//! It holds the one connection, asks for the library every [`LIST_EVERY`] (an unchanged
//! library answers in a few bytes) and the status every [`STATUS_EVERY`], sends what the
//! window asks for in between, and reconnects when the node goes away. It asks only for
//! what the node's `hello` offers, and never more often than the protocol lets it: at most
//! [`MAX_PER_SEC`] requests a second on a connection, polls, pages and the window's own
//! requests together, and a pass of `list` at most every [`PASS_EVERY`].

use std::collections::VecDeque;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::proto::{
    Call, ErrorCode, HelloOk, List, ListOk, MAX_LIST_PAGES, MAX_LISTED, MAX_PER_SEC, SettingsGetOk,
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
    /// Send this request.
    Do(Call),
    /// Ask for the library now, not at the next tick.
    Refresh,
}

/// Why a request got no result, as the window shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    /// The node's code, when the node refused it.
    pub code: Option<ErrorCode>,
    /// One line for people, already clean.
    pub text: String,
}

impl From<&Error> for Refusal {
    fn from(e: &Error) -> Self {
        Self {
            code: match e {
                Error::Node(body) => Some(body.code),
                _ => None,
            },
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
    /// [`Msg::Down`] that says why.
    Unknown(Call),
}

/// The window's end of a worker. Dropping it stops the thread at its next wake.
pub struct Worker {
    tx: Sender<Cmd>,
    rx: Receiver<Msg>,
    _thread: JoinHandle<()>,
}

impl Worker {
    /// Start a worker that connects with `connect` and calls `wake` after each message, so
    /// the window redraws.
    pub fn spawn(connect: Connect, wake: impl Fn() + Send + 'static) -> Self {
        let (tx, cmds) = mpsc::channel();
        let (msgs, rx) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("node".into())
            .spawn(move || run(connect, &cmds, &msgs, &wake))
            .expect("a thread to talk to the node");
        Self {
            tx,
            rx,
            _thread: thread,
        }
    }

    /// Send `call` to the node.
    pub fn send(&self, call: Call) {
        let _ = self.tx.send(Cmd::Do(call));
    }

    /// Ask for the library now.
    pub fn refresh(&self) {
        let _ = self.tx.send(Cmd::Refresh);
    }

    /// The messages that arrived since the last call.
    pub fn drain(&self) -> Vec<Msg> {
        self.rx.try_iter().collect()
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
    /// The connection is gone, or the far end stopped speaking the protocol.
    Lost(String),
    /// The window is gone.
    Quit,
}

fn run(mut connect: Connect, cmds: &Receiver<Cmd>, msgs: &Sender<Msg>, wake: &dyn Fn()) {
    let send = |m: Msg| {
        let ok = msgs.send(m).is_ok();
        wake();
        ok
    };
    let mut down: Option<String> = None;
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
                if !idle(cmds, RETRY, &send) {
                    return;
                }
                continue;
            }
        };
        let mut budget = Budget::new();
        let hello = link.hello().clone();
        if !send(Msg::Up(hello.clone())) {
            return;
        }
        let offers = |call: &Call| call.cap().is_none_or(|cap| hello.has(cap));
        let mut rev: Option<u64> = None;
        let mut next_list = Instant::now();
        // When the last pass was answered: the node had its first page by then, so a pass
        // [`PASS_EVERY`] after it is never early by the node's clock.
        let mut last_pass: Option<Instant> = None;
        let mut next_status = Instant::now();
        // Read once on each connection, again after each save, and again after a refusal.
        let mut next_settings = Some(Instant::now());
        let mut settings_wait = SETTINGS_RETRY;
        // The soonest a pass asked for now may start.
        let soonest = |last: Option<Instant>| {
            let now = Instant::now();
            last.map_or(now, |t| (t + PASS_EVERY).max(now))
        };
        let lost = 'connected: loop {
            let now = Instant::now();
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
                let asked = ask(&mut *link, &mut budget, call, true, &mut rev, &send);
                if pass {
                    let answered = Instant::now();
                    last_pass = Some(answered);
                    next_list = next_list.max(answered + PASS_EVERY);
                }
                match asked {
                    Asked::Answered if settings => settings_wait = SETTINGS_RETRY,
                    Asked::Refused if settings => {
                        next_settings = Some(Instant::now() + settings_wait);
                        settings_wait = (settings_wait * 2).min(SETTINGS_RETRY_MAX);
                    }
                    Asked::Answered | Asked::Refused => {}
                    Asked::Lost(why) => break 'connected why,
                    Asked::Quit => return,
                }
            }
            let wait = [Some(next_list), Some(next_status), next_settings]
                .into_iter()
                .flatten()
                .min()
                .unwrap_or(next_list)
                .saturating_duration_since(Instant::now());
            match cmds.recv_timeout(wait) {
                Ok(Cmd::Do(call)) => {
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
                    let asked = ask(&mut *link, &mut budget, call, false, &mut rev, &send);
                    if pass {
                        let answered = Instant::now();
                        last_pass = Some(answered);
                        next_list = next_list.max(answered + PASS_EVERY);
                    }
                    match asked {
                        Asked::Answered | Asked::Refused => {}
                        Asked::Lost(why) => break 'connected why,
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
        if !send(Msg::Down(lost.clone())) {
            return;
        }
        down = Some(lost);
        drop(link);
        // Not straight back: a node that is stopping, or one that drops each connection,
        // is not asked again in a tight loop.
        if !idle(cmds, RETRY / 4, &send) {
            return;
        }
    }
}

/// Wait `time` with no connection, answering each request at once with "not connected"
/// rather than holding it. False when the window is gone.
fn idle(cmds: &Receiver<Cmd>, time: Duration, send: &dyn Fn(Msg) -> bool) -> bool {
    let until = Instant::now() + time;
    loop {
        match cmds.recv_timeout(until.saturating_duration_since(Instant::now())) {
            Ok(Cmd::Do(call)) => {
                let result = Err(Refusal {
                    code: None,
                    text: "not connected to a node".into(),
                });
                if !send(Msg::Answer {
                    call,
                    result,
                    polled: false,
                }) {
                    return false;
                }
            }
            Ok(Cmd::Refresh) => {}
            Err(RecvTimeoutError::Timeout) => return true,
            Err(RecvTimeoutError::Disconnected) => return false,
        }
    }
}

fn ask(
    link: &mut dyn Link,
    budget: &mut Budget,
    call: Call,
    polled: bool,
    rev: &mut Option<u64>,
    send: &dyn Fn(Msg) -> bool,
) -> Asked {
    let result = match fetch(link, budget, &call) {
        // Options that cannot be read are no answer: they are asked for again, as after a
        // refusal, and the window says why it still has none.
        Ok((value, _))
            if matches!(call, Call::SettingsGet)
                && serde_json::from_value::<SettingsGetOk>(value.clone()).is_err() =>
        {
            Err(Refusal {
                code: None,
                text: "the node's answer could not be read".into(),
            })
        }
        Ok((value, whole)) => {
            if let Call::List(asked) = &call {
                // A list read only in part keeps no revision, so the next pass reads it all;
                // so does one read from a cursor, which starts part way. `fetch` read it as a
                // list, so its revision is a list's. `unchanged` holds only for the revision
                // the request carried: to a request with none, or another, it keeps none,
                // and the next pass reads the whole list.
                let unchanged = value.get("unchanged").and_then(Value::as_bool) == Some(true);
                *rev = (whole && asked.cursor.is_none())
                    .then(|| value.get("rev").and_then(Value::as_u64))
                    .flatten()
                    .filter(|r| !unchanged || asked.rev == Some(*r));
            }
            Ok(value)
        }
        Err(e @ Error::Node(_)) => Err(Refusal::from(&e)),
        Err(e) => {
            // The window asked for it: say that its outcome is not known, before the
            // connection's loss is reported.
            if !polled && !send(Msg::Unknown(call)) {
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
/// not whole.
fn fetch(link: &mut dyn Link, budget: &mut Budget, call: &Call) -> Result<(Value, bool), Error> {
    let first = budget.call(link, call)?;
    if !matches!(call, Call::List(_)) {
        return Ok((first, true));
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
    Ok((serde_json::to_value(&list).map_err(bad)?, whole))
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::fake::Fake;
    use crate::proto::{ListOk, Remove, VideoRef};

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
    /// made to refuse `settings.get` or lose itself on a method.
    struct Watched {
        link: Box<dyn Link>,
        log: Log,
        refuse_settings: Arc<Mutex<usize>>,
        /// `settings.get` answered with an empty object, after the refusals.
        blank_settings: Arc<Mutex<usize>>,
        lose_on: Option<&'static str>,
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
            self.link.call(call)
        }
    }

    type Log = Arc<Mutex<Vec<(&'static str, Instant)>>>;

    fn watched(
        fake: &Arc<Mutex<Fake>>,
        refuse_settings: usize,
        lose_on: Option<&'static str>,
    ) -> (Worker, Log) {
        watched_blank(fake, refuse_settings, 0, lose_on)
    }

    fn watched_blank(
        fake: &Arc<Mutex<Fake>>,
        refuse_settings: usize,
        blank_settings: usize,
        lose_on: Option<&'static str>,
    ) -> (Worker, Log) {
        let log: Log = Arc::default();
        let refusals = Arc::new(Mutex::new(refuse_settings));
        let blanks = Arc::new(Mutex::new(blank_settings));
        let (shared, noted) = (fake.clone(), log.clone());
        let worker = Worker::spawn(
            Box::new(move || {
                Ok(Box::new(Watched {
                    link: Fake::connect(&shared)?,
                    log: noted.clone(),
                    refuse_settings: refusals.clone(),
                    blank_settings: blanks.clone(),
                    lose_on,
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
        let (worker, log) = watched_blank(&fake, 0, 2, None);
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
        let (v, whole) = fetch(node, &mut Budget::new(), &Call::List(List::default())).unwrap();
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
        );
        assert_eq!(rev, None);
        // Exactly the limit, with nothing after it: whole.
        let (list, whole) = read_from(&mut one_page(MAX_LISTED));
        assert_eq!(list.videos.map(|v| v.len()), Some(MAX_LISTED));
        assert!(!list.truncated && whole);
        let mut node = one_page(MAX_LISTED);
        ask(&mut node, &mut Budget::new(), call, true, &mut rev, &|_| {
            true
        });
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
                ask(&mut node, &mut budget, call, true, &mut rev, &|_| true),
                Asked::Answered
            ));
        }
        // 23 pages, two passes of them, and a request from the window between.
        for _ in 0..2 {
            let (v, whole) = fetch(&mut node, &mut budget, &Call::List(List::default())).unwrap();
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
                    &|_| true
                ),
                Asked::Answered
            ));
        }
        assert_eq!(node.refused, 0);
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
