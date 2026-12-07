//! The thread that talks to the node, so the window never waits on a socket.
//!
//! It holds the one connection, asks for the library every [`LIST_EVERY`] (an unchanged
//! library answers in a few bytes) and the status every [`STATUS_EVERY`], sends what the
//! window asks for in between, and reconnects when the node goes away. It asks only for
//! what the node's `hello` offers.

use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::proto::{Call, ErrorCode, HelloOk, List, ListOk, MAX_LIST_PAGES, MAX_LISTED};
use crate::socket::{self, Error};

/// How often the library is asked for.
pub const LIST_EVERY: Duration = Duration::from_secs(2);
/// How often the node's status is asked for.
pub const STATUS_EVERY: Duration = Duration::from_secs(5);
/// How long it waits before connecting again.
pub const RETRY: Duration = Duration::from_secs(2);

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

/// What became of one request.
enum Asked {
    /// The node answered (a result or a refusal); the connection is fine.
    Answered,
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
        let hello = link.hello().clone();
        if !send(Msg::Up(hello.clone())) {
            return;
        }
        let offers = |call: &Call| call.cap().is_none_or(|cap| hello.has(cap));
        let mut rev: Option<u64> = None;
        let mut next_list = Instant::now();
        let mut next_status = Instant::now();
        let mut settings_due = true;
        let lost = 'connected: loop {
            let now = Instant::now();
            let mut polls = Vec::new();
            if settings_due {
                polls.push(Call::SettingsGet);
                settings_due = false;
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
                match ask(&mut *link, call, true, &mut rev, &send) {
                    Asked::Answered => {}
                    Asked::Lost(why) => break 'connected why,
                    Asked::Quit => return,
                }
            }
            let wait = next_list
                .min(next_status)
                .saturating_duration_since(Instant::now());
            match cmds.recv_timeout(wait) {
                Ok(Cmd::Do(call)) => {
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
                    settings_due |= matches!(call, Call::SettingsSet(_));
                    match ask(&mut *link, call, false, &mut rev, &send) {
                        Asked::Answered => {}
                        Asked::Lost(why) => break 'connected why,
                        Asked::Quit => return,
                    }
                    if changes {
                        next_list = Instant::now();
                        next_status = Instant::now();
                    }
                }
                Ok(Cmd::Refresh) => next_list = Instant::now(),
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
    call: Call,
    polled: bool,
    rev: &mut Option<u64>,
    send: &dyn Fn(Msg) -> bool,
) -> Asked {
    let result = match fetch(link, &call) {
        Ok((value, whole)) => {
            if matches!(call, Call::List(_)) {
                // A list read only in part keeps no revision, so the next pass reads it all.
                *rev = whole
                    .then(|| value.get("rev").and_then(Value::as_u64))
                    .flatten();
            }
            Ok(value)
        }
        Err(e @ Error::Node(_)) => Err(Refusal::from(&e)),
        Err(e) => return Asked::Lost(e.to_string()),
    };
    if send(Msg::Answer {
        call,
        result,
        polled,
    }) {
        Asked::Answered
    } else {
        Asked::Quit
    }
}

/// The node's answer to `call`, and whether it is whole. A `list` page with more after it
/// is followed to the last page and handed on as one list: the first page's revision, so a
/// list that changed while it was read is read again next time, and every page's videos.
/// A pass stops at [`MAX_LISTED`] videos or [`MAX_LIST_PAGES`] pages, whatever the node
/// sends; such a list says `truncated` and is not whole.
fn fetch(link: &mut dyn Link, call: &Call) -> Result<(Value, bool), Error> {
    let first = link.call(call)?;
    if !matches!(call, Call::List(_)) || first.get("next").is_none() {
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
        let page = link.call(&Call::List(List {
            rev: None,
            cursor: Some(cursor),
        }))?;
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
    use crate::proto::{ListOk, VideoRef};

    fn wait_for(worker: &Worker, mut want: impl FnMut(&Msg) -> bool) -> Vec<Msg> {
        let until = Instant::now() + Duration::from_secs(10);
        let mut seen = Vec::new();
        while Instant::now() < until {
            for m in worker.drain() {
                let done = want(&m);
                seen.push(m);
                if done {
                    return seen;
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("not seen: {seen:?}");
    }

    #[test]
    fn it_polls_what_the_node_offers_and_sends_what_it_is_asked() {
        let fake = Arc::new(Mutex::new(Fake::new().without(crate::proto::cap::SETTINGS)));
        let shared = fake.clone();
        let worker = Worker::spawn(Box::new(move || Fake::connect(&shared)), || {});
        let seen = wait_for(&worker, |m| {
            matches!(
                m,
                Msg::Answer {
                    call: Call::List(_),
                    ..
                }
            )
        });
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
        wait_for(&worker, |m| {
            matches!(
                m,
                Msg::Answer {
                    call: Call::Pause(_),
                    result: Ok(_),
                    polled: false
                }
            )
        });
        // A change brings the library at once, with the revision it last had.
        let seen = wait_for(&worker, |m| {
            matches!(
                m,
                Msg::Answer {
                    call: Call::List(_),
                    ..
                }
            )
        });
        let Some(Msg::Answer {
            call: Call::List(List { rev: Some(_), .. }),
            ..
        }) = seen.last()
        else {
            panic!("{seen:?}");
        };
        assert!(fake.lock().unwrap().video(&a).unwrap().paused);

        // A node without the settings capability is never asked for them.
        assert!(!fake.lock().unwrap().methods().contains(&"settings.get"));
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
        wait_for(&worker, |m| matches!(m, Msg::Down(why) if why == "no node"));
        worker.send(Call::Status);
        let seen = wait_for(&worker, |m| matches!(m, Msg::Answer { .. }));
        let Some(Msg::Answer { result: Err(r), .. }) = seen.last() else {
            panic!("{seen:?}");
        };
        assert_eq!(r.text, "not connected to a node");
        std::thread::sleep(RETRY + Duration::from_millis(300));
        assert!(*tries.lock().unwrap() >= 2);
        assert!(
            worker.drain().iter().all(|m| !matches!(m, Msg::Down(_))),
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
        let seen = wait_for(&worker, |m| {
            matches!(
                m,
                Msg::Answer {
                    call: Call::List(_),
                    ..
                }
            )
        });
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

    /// A node that always says there is one more page.
    /// A node that always says there is one more page, of `.2` videos.
    struct Endless(HelloOk, usize, usize);

    impl Link for Endless {
        fn hello(&self) -> &HelloOk {
            &self.0
        }

        fn call(&mut self, _: &Call) -> Result<Value, Error> {
            self.1 += 1;
            let video = |i: usize| {
                serde_json::json!({"a": format!("v{}-{i}", self.1), "title": "", "state": "seeding",
                    "paused": false, "reasons": [], "size": 0, "held": 0, "received": 0,
                    "seeders": 0, "added_at": 0})
            };
            let videos: Vec<Value> = (0..self.2).map(video).collect();
            Ok(serde_json::json!({"rev": 1, "videos": videos, "next": "more"}))
        }
    }

    fn read_from(node: &mut Endless) -> (ListOk, bool) {
        let (v, whole) = fetch(node, &Call::List(List::default())).unwrap();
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
            Call::List(List::default()),
            true,
            &mut rev,
            &|_| true,
        );
        assert!(matches!(asked, Asked::Answered));
        assert_eq!(rev, None);
    }

    #[test]
    fn a_lost_connection_is_reported_and_made_again() {
        let fake = Arc::new(Mutex::new(Fake::new()));
        let shared = fake.clone();
        let worker = Worker::spawn(Box::new(move || Fake::connect(&shared)), || {});
        wait_for(&worker, |m| matches!(m, Msg::Up(_)));
        fake.lock().unwrap().go_away();
        wait_for(&worker, |m| matches!(m, Msg::Down(_)));
        fake.lock().unwrap().come_back();
        wait_for(&worker, |m| matches!(m, Msg::Up(_)));
    }
}
