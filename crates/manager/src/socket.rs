//! The client end of a node's control socket (`docs/nfx/control.md`): one connection, one
//! request at a time, a reply read only after its length is known to be within the limit.
//!
//! Before connecting it checks what the node checks: the socket's directory is this user's
//! and closed to everyone else, and the socket is this user's. After connecting, the process
//! at the other end must run as this user too. A remote node reached through `ssh -L` passes
//! that check by its local end (the ssh client): what it sends is still hostile, and the
//! window treats it so ([`crate::text`]).

use std::fmt;
use std::io::{ErrorKind, Read as _, Write as _};
use std::net::Shutdown;
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
use std::os::unix::net::{UnixDatagram, UnixStream};
use std::path::Path;
use std::time::{Duration, Instant};

use rustix::io::Errno;
use rustix::net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType, sockopt};
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::proto::{self, Call, Class, ErrorBody, ErrorCode, Hello, HelloOk, Reply, Request};
use crate::text;

/// How long a request that changes nothing may wait for its reply to start: well above the
/// protocol's per-frame limit.
pub const REPLY: Duration = Duration::from_secs(60);
/// The longest one change takes the node, in seconds: an `add` looks for the video for
/// [`proto::ADD_SECS`] and only then says that nobody seeds it, and may take up to 10 s more
/// to record one it found (`docs/nfx/control.md` §4.7).
const ADD_ALL: u64 = proto::ADD_SECS + 10;
/// How long a request that changes something may wait for its reply to start. The library makes
/// one change at a time (`docs/nfx/control.md` §2), so before this one may come an `add` of
/// every other client the node has.
pub const CHANGE_REPLY: Duration =
    Duration::from_secs(proto::MAX_CONNECTIONS as u64 * ADD_ALL + 20);
/// How long a `publish` may wait for its reply to start: long enough for a refusal, or for a
/// short clip. The node copies and hashes a whole package, which can take minutes, and answers
/// nothing else on the connection meanwhile (`docs/nfx/control.md` §2). One not answered by
/// then is left to the node ([`Error::Unanswered`]) and read back by its attempt with
/// `publish.status` ([`crate::worker`]), never sent again.
pub const PUBLISH_REPLY: Duration = Duration::from_secs(3);
/// How long a reply may take to arrive whole once its first byte has
/// (`docs/nfx/control.md` §2).
pub const FRAME: Duration = Duration::from_secs(proto::FRAME_SECS);

/// What to do about a socket this program may not reach.
const ANEW: &str = "this window may not reach the socket there is now, which was made after the \
window opened. Close the window and open it again";

/// Why a request got no answer.
#[derive(Debug)]
pub enum Error {
    /// The socket is somewhere another user could reach (why).
    Place(String),
    /// Connecting, reading or writing failed.
    Io(std::io::Error),
    /// The node did not begin to answer in the time the request had: it may be at it still.
    /// The connection is closed, so that a late answer is never read as the next one's.
    Unanswered,
    /// The process at the other end does not run as this user.
    Peer,
    /// The other end does not speak this protocol (what it got wrong).
    Protocol(&'static str),
    /// The node refused the request.
    Node(ErrorBody),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Place(why) => write!(f, "{why}"),
            Self::Io(e) => write!(f, "{}", text::line(&e.to_string(), text::DETAIL)),
            Self::Unanswered => write!(f, "the node did not answer in time"),
            Self::Peer => write!(f, "the process at the socket does not run as this user"),
            Self::Protocol(what) => write!(f, "the node does not speak this protocol: {what}"),
            Self::Node(e) => write!(f, "{}", refusal(e)),
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

/// Why a socket in its right place was not reached. It is this user's own, so what forbids it is
/// this program's sandbox: where the socket's directory is not the node's alone, that lets it
/// reach the socket there was when the window opened, and no later one.
fn not_reached(e: std::io::Error) -> Error {
    match e.kind() {
        std::io::ErrorKind::PermissionDenied => Error::Place(ANEW.into()),
        _ => Error::Io(e),
    }
}

/// A refusal as one line: the code's own words (never the node's), and the field it names.
pub fn refusal(e: &ErrorBody) -> String {
    let what = match e.code {
        ErrorCode::Unknown => "refused",
        code => code.text(),
    };
    match &e.field {
        Some(field) => format!("{what} ({})", text::line(field, 40)),
        None => what.to_owned(),
    }
}

/// What this window calls itself in `hello`.
pub fn client_name() -> String {
    format!("nutflix-manager/{}", env!("CARGO_PKG_VERSION"))
}

/// One connection to a node, past `hello`.
pub struct Client {
    stream: UnixStream,
    next: u32,
    hello: HelloOk,
    /// How long a reply may take to start (that to a change, `change`; to a `publish`,
    /// `publish`), and then to arrive whole.
    reply: Duration,
    change: Duration,
    publish: Duration,
    frame: Duration,
    /// When all of it must be over, whatever the waits above leave a reply.
    by: Option<Instant>,
}

impl Client {
    /// Connect to the socket at `path` and say `hello`.
    pub fn connect(path: &Path) -> Result<Self, Error> {
        Self::reach(path, &client_name(), REPLY, CHANGE_REPLY, None)
    }

    /// [`Client::connect`] by the name `client`, for what is asked at once: the connection is
    /// good for `all`, from here to the end of its last reply.
    pub fn connect_as(path: &Path, client: &str, all: Duration) -> Result<Self, Error> {
        Self::reach(path, client, all, all, Some(Instant::now() + all))
    }

    fn reach(
        path: &Path,
        client: &str,
        reply: Duration,
        change: Duration,
        by: Option<Instant>,
    ) -> Result<Self, Error> {
        check_place(path)?;
        let wait = by.map_or(reply, |by| by.saturating_duration_since(Instant::now()));
        if wait.is_zero() {
            return Err(Error::Unanswered);
        }
        let stream = dial(path, wait).map_err(not_reached)?;
        let peer = sockopt::socket_peercred(&stream).map_err(std::io::Error::from)?;
        if peer.uid != rustix::process::geteuid() {
            return Err(Error::Peer);
        }
        Self::greet(stream, client, reply, change, by)
    }

    /// Say `hello` over a stream that is already connected (the checks are the caller's).
    pub fn over(stream: UnixStream) -> Result<Self, Error> {
        Self::greet(stream, &client_name(), REPLY, CHANGE_REPLY, None)
    }

    fn greet(
        stream: UnixStream,
        client: &str,
        reply: Duration,
        change: Duration,
        by: Option<Instant>,
    ) -> Result<Self, Error> {
        let mut c = Self {
            stream,
            next: 1,
            reply,
            change,
            publish: PUBLISH_REPLY,
            frame: FRAME,
            by,
            hello: HelloOk {
                proto: 0,
                version: String::new(),
                node: None,
                caps: Vec::new(),
                pinned: Vec::new(),
                namespaces: Vec::new(),
            },
        };
        let hello = Call::Hello(Hello {
            proto: proto::PROTO,
            client: client.to_owned(),
        });
        let hello: HelloOk = c.call_as(&hello)?;
        if hello.proto != proto::PROTO {
            return Err(Error::Protocol("it answered hello with another version"));
        }
        c.hello = hello;
        Ok(c)
    }

    /// What the node said to `hello`.
    pub fn hello(&self) -> &HelloOk {
        &self.hello
    }

    /// Send `call` and read its reply. Limits are checked here first, so a request the node
    /// would refuse for its length is never sent.
    pub fn call(&mut self, call: &Call) -> Result<Value, Error> {
        call.check().map_err(Error::Node)?;
        let id = self.next;
        self.next = self.next.checked_add(1).unwrap_or(1);
        let frame = proto::encode(&Request::new(id, call))
            .map_err(|_| Error::Protocol("a request too large to send"))?;
        if let Some(by) = self.by {
            let left = by.saturating_duration_since(Instant::now());
            if left.is_zero() {
                let _ = self.stream.shutdown(Shutdown::Both);
                return Err(Error::Unanswered);
            }
            self.stream.set_write_timeout(Some(left))?;
        }
        if let Err(e) = self.stream.write_all(&frame) {
            // Part of a request may have gone: nothing more can be said on this stream.
            let _ = self.stream.shutdown(Shutdown::Both);
            return Err(e.into());
        }
        let start = match (call, call.class()) {
            (Call::Publish(_), _) => self.publish,
            (_, Class::Read) => self.reply,
            (_, Class::Change | Class::Destructive) => self.change,
        };
        let body = self.read_frame(start)?;
        let reply: Reply =
            proto::decode(&body).map_err(|_| Error::Protocol("a reply that is not one"))?;
        if reply.id != id {
            return Err(Error::Protocol("a reply to another request"));
        }
        match (reply.result, reply.error) {
            (Some(result), None) => Ok(result),
            (None, Some(error)) => Err(Error::Node(error)),
            _ => Err(Error::Protocol("a reply with both parts or neither")),
        }
    }

    /// One reply frame's body. Its first byte may take up to `reply`; from then on the rest
    /// of it, header and body, must arrive within `frame` all told, however it trickles in, and
    /// neither goes on past `by`.
    /// A reply that does not, or never starts, ends the connection: a late one would
    /// otherwise be read as the answer to the next request.
    fn read_frame(&mut self, reply: Duration) -> Result<Vec<u8>, Error> {
        let (frame, all) = (self.frame, self.by);
        let within = |wait: Duration| {
            let by = Instant::now() + wait;
            all.map_or(by, |all| all.min(by))
        };
        let stream = &mut self.stream;
        let whole = (|| {
            let mut header = [0u8; 4];
            read_by(stream, &mut header[..1], within(reply), || {
                Error::Unanswered
            })?;
            let deadline = within(frame);
            let late = || {
                let why = "the node's reply did not arrive whole in time";
                Error::Io(std::io::Error::new(ErrorKind::TimedOut, why))
            };
            read_by(stream, &mut header[1..], deadline, late)?;
            let len = proto::frame_len(header)
                .map_err(|_| Error::Protocol("a reply that is empty or over the frame limit"))?;
            let mut body = vec![0u8; len];
            read_by(stream, &mut body, deadline, late)?;
            Ok(body)
        })();
        if whole.is_err() {
            let _ = self.stream.shutdown(Shutdown::Both);
        }
        whole
    }

    /// [`Client::call`], read as the reply type `T`.
    pub fn call_as<T: DeserializeOwned>(&mut self, call: &Call) -> Result<T, Error> {
        let value = self.call(call)?;
        serde_json::from_value(value).map_err(|_| Error::Protocol("a reply of another shape"))
    }
}

/// Connect to the socket at `path`. Neither that nor a request sent on it later waits longer than
/// `wait` for a node that takes nothing in.
fn dial(path: &Path, wait: Duration) -> std::io::Result<UnixStream> {
    let (unix, stream) = (AddressFamily::UNIX, SocketType::STREAM);
    let socket = rustix::net::socket_with(unix, stream, SocketFlags::CLOEXEC, None)?;
    sockopt::set_socket_timeout(&socket, sockopt::Timeout::Send, Some(wait))?;
    rustix::net::connect(&socket, &SocketAddrUnix::new(path)?)?;
    Ok(socket.into())
}

/// Whether a node listens on `socket`, and did not leave the file behind as it died. A datagram
/// socket cannot be connected to it, so the kernel answers this and the node notices nothing.
/// A socket that this user may not write to counts as one: connecting to it then says why.
pub fn listens(socket: &Path) -> bool {
    let connected = UnixDatagram::unbound().and_then(|probe| probe.connect(socket));
    let why = connected.err().and_then(|e| Errno::from_io_error(&e));
    matches!(why, Some(Errno::PROTOTYPE | Errno::ACCESS))
}

/// Fill `buf` from `stream` by `deadline`, each read waiting no longer than what is left.
/// Running out of time is the error `late`.
fn read_by(
    stream: &mut UnixStream,
    mut buf: &mut [u8],
    deadline: Instant,
    late: fn() -> Error,
) -> Result<(), Error> {
    while !buf.is_empty() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(late());
        }
        stream.set_read_timeout(Some(left))?;
        match stream.read(buf) {
            Ok(0) => return Err(Error::Io(ErrorKind::UnexpectedEof.into())),
            Ok(n) => buf = &mut buf[n..],
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                return Err(late());
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// Refuse a socket another user could have put there: its directory must pass
/// ([`check_dir`]), and the socket be a socket of this user's. This is what the node checks
/// when it binds.
pub fn check_place(path: &Path) -> Result<(), Error> {
    check_dir(path)?;
    let refuse = |why: &str| misplaced(path, why);
    let me = rustix::process::geteuid().as_raw();
    let s = std::fs::symlink_metadata(path).map_err(|_| refuse("there is no socket there"))?;
    if !s.file_type().is_socket() {
        return Err(refuse("it is not a socket"));
    }
    if s.uid() != me {
        return Err(refuse("the socket belongs to another user"));
    }
    // Told from what this program's sandbox forbids ([`not_reached`]).
    if s.mode() & 0o200 == 0 {
        return Err(refuse("this user may not write to the socket"));
    }
    Ok(())
}

fn misplaced(path: &Path, why: &str) -> Error {
    let path = text::line(&path.display().to_string(), text::ADDRESS);
    Error::Place(format!("{path}: {why}"))
}

/// The directory of the socket at `path`: refused unless it is a directory (not a symlink) of
/// this user's, closed to group and others.
pub fn check_dir(path: &Path) -> Result<&Path, Error> {
    let refuse = |why: &str| misplaced(path, why);
    if !path.is_absolute() {
        return Err(refuse("the socket's path must be absolute"));
    }
    let Some(dir) = path.parent() else {
        return Err(refuse("the socket's path has no directory"));
    };
    let me = rustix::process::geteuid().as_raw();
    let d = std::fs::symlink_metadata(dir).map_err(|_| refuse("its directory cannot be read"))?;
    if !d.is_dir() {
        return Err(refuse(
            "its directory is not a directory (a symlink is refused)",
        ));
    }
    if d.uid() != me {
        return Err(refuse("its directory belongs to another user"));
    }
    if d.mode() & 0o077 != 0 {
        return Err(refuse("its directory is open to group or others"));
    }
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;

    use super::*;
    use crate::proto::{Done, List, ListOk};

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "nutflix-manager-socket-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).unwrap();
        d
    }

    fn hello_ok() -> HelloOk {
        HelloOk {
            proto: proto::PROTO,
            version: "0.1.4".into(),
            node: Some("ab".repeat(32)),
            caps: vec!["library".into()],
            pinned: Vec::new(),
            namespaces: vec!["nfx:testnet:1".into()],
        }
    }

    /// A node that reads each request and answers with what `answer` makes of it.
    fn node(dir: &Path, answer: impl Fn(&Request) -> Vec<u8> + Send + 'static) -> PathBuf {
        node_with(dir, move |request, s| s.write_all(&answer(request)))
    }

    fn honest(request: &Request) -> Vec<u8> {
        let reply = match request.method.as_str() {
            "hello" => Reply::ok(request.id, &hello_ok()),
            "list" => Reply::ok(
                request.id,
                &ListOk {
                    rev: 3,
                    unchanged: true,
                    ..ListOk::default()
                },
            ),
            "pause" => Reply::err_with(request.id, ErrorBody::about(ErrorCode::NotFound, "a")),
            _ => Reply::ok(request.id, &Done {}),
        };
        proto::encode(&reply).unwrap()
    }

    #[test]
    fn it_says_hello_and_reads_replies_in_order() {
        let dir = scratch("honest");
        let mut c = Client::connect(&node(&dir, honest)).unwrap();
        assert_eq!(c.hello().node.as_deref(), Some("ab".repeat(32).as_str()));
        let list: ListOk = c
            .call_as(&Call::List(List {
                rev: Some(2),
                cursor: None,
            }))
            .unwrap();
        assert_eq!((list.rev, list.unchanged), (3, true));
        let refused = c.call(&Call::Pause(proto::VideoRef { a: "x".into() }));
        match refused {
            Err(Error::Node(e)) => assert_eq!(refusal(&e), "not found (a)"),
            other => panic!("{other:?}"),
        }
        // A request over a length limit is refused here and never sent.
        let long = Call::Add(proto::VideoRef {
            a: "a".repeat(proto::limit::ADDRESS + 1),
        });
        assert!(matches!(c.call(&long), Err(Error::Node(e)) if e.code == ErrorCode::Invalid));
        c.call(&Call::Status).unwrap();
    }

    /// What a fake node sends back to a request.
    type Answer = fn(&Request) -> Vec<u8>;

    #[test]
    fn it_refuses_a_node_that_does_not_speak_the_protocol() {
        let cases: [(&str, Answer, &str); 5] = [
            (
                "version",
                |r| {
                    proto::encode(&Reply::ok(
                        r.id,
                        &HelloOk {
                            proto: 2,
                            ..hello_ok()
                        },
                    ))
                    .unwrap()
                },
                "another version",
            ),
            (
                "id",
                |r| proto::encode(&Reply::ok(r.id + 1, &hello_ok())).unwrap(),
                "another request",
            ),
            (
                "huge",
                |_| ((proto::MAX_FRAME + 1) as u32).to_be_bytes().to_vec(),
                "frame limit",
            ),
            (
                "shape",
                |r| proto::encode(&Reply::ok(r.id, &serde_json::json!({"proto": "x"}))).unwrap(),
                "another shape",
            ),
            (
                "both",
                |r| {
                    let mut reply = Reply::ok(r.id, &hello_ok());
                    reply.error = Some(ErrorBody::new(ErrorCode::Internal));
                    proto::encode(&reply).unwrap()
                },
                "both parts",
            ),
        ];
        for (name, answer, why) in cases {
            let dir = scratch(name);
            match Client::connect(&node(&dir, answer)) {
                Err(Error::Protocol(what)) => assert!(what.contains(why), "{name}: {what}"),
                Err(other) => panic!("{name}: {other}"),
                Ok(_) => panic!("{name}: connected"),
            }
        }
    }

    #[test]
    fn a_socket_its_sandbox_does_not_reach_is_not_a_node_that_is_gone() {
        let said = |e: rustix::io::Errno| not_reached(e.into()).to_string();
        assert!(said(rustix::io::Errno::ACCESS).ends_with("Close the window and open it again"));
        assert!(said(rustix::io::Errno::CONNREFUSED).contains("refused"));
    }

    #[test]
    fn it_refuses_a_socket_another_user_could_reach() {
        let dir = scratch("place");
        let path = node(&dir, honest);
        for mode in [0o750, 0o705, 0o777] {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode)).unwrap();
            let e = Client::connect(&path).err().unwrap().to_string();
            assert!(e.contains("open to group or others"), "{e}");
        }
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        let link = scratch("place-link");
        std::os::unix::fs::symlink(&dir, link.join("dir")).unwrap();
        let e = Client::connect(&link.join("dir").join("control.sock"))
            .err()
            .unwrap()
            .to_string();
        assert!(e.contains("symlink is refused"), "{e}");

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();
        let e = Client::connect(&path).err().unwrap().to_string();
        assert!(e.contains("may not write to the socket"), "{e}");

        let file = dir.join("not-a-socket");
        std::fs::write(&file, b"").unwrap();
        let e = Client::connect(&file).err().unwrap().to_string();
        assert!(e.contains("not a socket"), "{e}");
        let e = Client::connect(Path::new("relative.sock"))
            .err()
            .unwrap()
            .to_string();
        assert!(e.contains("absolute"), "{e}");
        let e = Client::connect(&dir.join("absent.sock"))
            .err()
            .unwrap()
            .to_string();
        assert!(e.contains("no socket there"), "{e}");
    }

    /// A node that says `hello`, then answers each request as `answer` writes it to the
    /// stream, slowly if it likes.
    fn writing_node(
        dir: &Path,
        answer: impl Fn(&Request, &mut UnixStream) -> std::io::Result<()> + Send + 'static,
    ) -> PathBuf {
        node_with(dir, move |request, s| {
            if request.method == "hello" {
                s.write_all(&honest(request))
            } else {
                answer(request, s)
            }
        })
    }

    /// A node that reads each request and lets `answer` write what it sends back.
    fn node_with(
        dir: &Path,
        answer: impl Fn(&Request, &mut UnixStream) -> std::io::Result<()> + Send + 'static,
    ) -> PathBuf {
        let path = dir.join("control.sock");
        let listener = UnixListener::bind(&path).unwrap();
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            loop {
                let mut header = [0u8; 4];
                if s.read_exact(&mut header).is_err() {
                    return;
                }
                let mut body = vec![0u8; proto::frame_len(header).unwrap()];
                if s.read_exact(&mut body).is_err() {
                    return;
                }
                let request: Request = proto::decode(&body).unwrap();
                if answer(&request, &mut s).is_err() {
                    return;
                }
            }
        });
        path
    }

    #[test]
    fn a_reply_that_trickles_in_past_the_frame_limit_ends_the_connection() {
        let dir = scratch("trickle");
        let path = writing_node(&dir, |request, s| {
            let frame = proto::encode(&Reply::ok(request.id, &Done {})).unwrap();
            if request.method == "status" {
                // Slow to start, then whole at once: within the limit, which runs from the
                // first byte.
                std::thread::sleep(Duration::from_millis(600));
                return s.write_all(&frame);
            }
            // Each byte well within one read's wait, the whole far beyond the frame's.
            for b in frame {
                s.write_all(&[b])?;
                std::thread::sleep(Duration::from_millis(60));
            }
            Ok(())
        });
        let mut c = Client::connect(&path).unwrap();
        c.frame = Duration::from_millis(400);
        c.call(&Call::Status).unwrap();
        let began = Instant::now();
        let late = c.call(&Call::Keys);
        let took = began.elapsed();
        match late {
            Err(Error::Io(e)) => {
                assert_eq!(e.kind(), ErrorKind::TimedOut);
                assert!(e.to_string().contains("did not arrive whole"), "{e}");
            }
            other => panic!("{other:?}"),
        }
        assert!(took < Duration::from_millis(900), "{took:?}");
        // The connection is closed: nothing more is read from it.
        assert!(matches!(c.call(&Call::Status), Err(Error::Io(_))));
    }

    #[test]
    fn a_reply_that_never_starts_is_given_up_on_and_the_connection_with_it() {
        let dir = scratch("silent");
        // Each answer comes, but late.
        let path = writing_node(&dir, |request, s| {
            std::thread::sleep(Duration::from_millis(700));
            s.write_all(&honest(request))
        });
        let mut c = Client::connect(&path).unwrap();
        c.reply = Duration::from_millis(300);
        match c.call(&Call::Status) {
            Err(e @ Error::Unanswered) => {
                assert_eq!(e.to_string(), "the node did not answer in time");
            }
            other => panic!("{other:?}"),
        }
        // The stream is closed: the late answer is never read as the next one's.
        std::thread::sleep(Duration::from_millis(600));
        match c.call(&Call::Status) {
            Err(Error::Io(e)) => assert_eq!(e.kind(), ErrorKind::BrokenPipe, "{e}"),
            other => panic!("{other:?}"),
        }
    }

    /// How long a connection good for 400 ms takes to say `hello` to the node at `path` and get its
    /// status, or to give up on either.
    fn asked_at_once(path: &Path) -> (Duration, Result<Value, Error>) {
        let began = Instant::now();
        let status = Client::connect_as(path, "test", Duration::from_millis(400))
            .and_then(|mut c| c.call(&Call::Status));
        (began.elapsed(), status)
    }

    #[test]
    fn what_is_asked_at_once_is_over_in_time_however_the_node_stalls() {
        type Stalls = fn(&Request, &mut UnixStream) -> std::io::Result<()>;
        let cases: [(&str, Stalls); 3] = [
            // The reply starts at once, and then stops.
            ("hello-stalls", |request, s| {
                s.write_all(&honest(request)[..6])
            }),
            ("status-stalls", |request, s| {
                let reply = honest(request);
                let sent = if request.method == "hello" {
                    reply.len()
                } else {
                    6
                };
                s.write_all(&reply[..sent])
            }),
            // Each reply in time, the two of them not.
            ("both-slow", |request, s| {
                std::thread::sleep(Duration::from_millis(300));
                s.write_all(&honest(request))
            }),
        ];
        for (name, answer) in cases {
            let (took, status) = asked_at_once(&node_with(&scratch(name), answer));
            assert!(status.is_err(), "{name}");
            assert!(took < Duration::from_millis(1500), "{name}: {took:?}");
        }
        let (_, status) = asked_at_once(&node(&scratch("at-once"), honest));
        status.unwrap();
    }

    #[test]
    fn a_node_that_takes_no_connection_is_not_waited_for() {
        let path = scratch("full").join("control.sock");
        let (unix, stream) = (AddressFamily::UNIX, SocketType::STREAM);
        let full = rustix::net::socket_with(unix, stream, SocketFlags::CLOEXEC, None).unwrap();
        rustix::net::bind(&full, &SocketAddrUnix::new(&path).unwrap()).unwrap();
        rustix::net::listen(&full, 0).unwrap();
        // The one connection it has room for.
        let _first = UnixStream::connect(&path).unwrap();
        // What is left counts, not the wait each reply has, and nothing left is not no limit.
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for left in [400, 0].map(Duration::from_millis) {
                let began = Instant::now();
                let by = Some(began + left);
                let reached = Client::reach(&path, "test", REPLY, REPLY, by);
                let _ = tx.send((began.elapsed(), reached.is_ok()));
            }
        });
        for _ in 0..2 {
            let (took, reached) = rx
                .recv_timeout(Duration::from_secs(10))
                .expect("it waits on");
            assert!(!reached);
            assert!(took < Duration::from_millis(1500), "{took:?}");
        }
    }

    /// It tells a node that listens from the socket file of one that died, and the node hears
    /// nothing of it.
    #[test]
    fn a_node_listens_until_it_ends_and_is_not_told_who_looks() {
        let path = scratch("listens").join("control.sock");
        assert!(!listens(&path), "no file");
        let node = UnixListener::bind(&path).unwrap();
        node.set_nonblocking(true).unwrap();
        assert!(listens(&path));
        let heard = node.accept().unwrap_err().kind();
        assert_eq!(heard, ErrorKind::WouldBlock);
        drop(node);
        // A test beside this one that starts a program gives it a copy of the socket until that
        // program runs.
        for _ in 0..1000 {
            if !listens(&path) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(path.exists() && !listens(&path), "left behind");
    }

    #[test]
    fn a_change_waits_longer_for_its_reply_to_start_and_a_publish_less_long() {
        // Longer than the node may take over an `add` of each client it has, all of videos
        // nobody seeds and each answered at the very end of the node's own wait.
        let all = proto::MAX_CONNECTIONS as u64 * (proto::ADD_SECS + 10);
        assert!(CHANGE_REPLY > Duration::from_secs(all));
        // As the protocol's text has it.
        assert_eq!(CHANGE_REPLY, Duration::from_secs(5 * 60));
        assert!(PUBLISH_REPLY < REPLY);
        let dir = scratch("waits");
        let path = writing_node(&dir, |request, s| {
            std::thread::sleep(Duration::from_millis(500));
            s.write_all(&honest(request))
        });
        let mut c = Client::connect(&path).unwrap();
        // A change is answered where a read would have been given up on.
        c.reply = Duration::from_millis(200);
        c.change = Duration::from_secs(5);
        let v = || proto::VideoRef { a: "x".into() };
        let remove = proto::Remove {
            a: "x".into(),
            delete_files: false,
        };
        for change in [Call::Add(v()), Call::Resume(v()), Call::Remove(remove)] {
            c.call(&change).unwrap();
        }
        // A publish is left to the node where any other request is answered.
        c.reply = Duration::from_secs(5);
        c.publish = Duration::from_millis(200);
        c.call(&Call::Status).unwrap();
        let publish = Call::Publish(proto::Publish {
            attempt: "0".repeat(proto::ATTEMPT_HEX),
            package: "/srv/package".into(),
            key: "npub14w46h2at4w46h2at4w46h2at4w46h2at4w46h2at4w46h2at4w4scf6zts".into(),
            title: "t".into(),
            description: None,
            alt: None,
            tags: Vec::new(),
        });
        assert!(matches!(c.call(&publish), Err(Error::Unanswered)));
    }

    #[test]
    fn a_refusal_shows_the_code_s_words_and_never_the_node_s() {
        let mut e = ErrorBody::new(ErrorCode::Invalid);
        e.message = "\u{202e}click here: https://evil.example".into();
        assert_eq!(refusal(&e), "a value was refused");
        e.field = Some("relays\u{200b}\n".into());
        assert_eq!(refusal(&e), "a value was refused (relays)");
        let unknown: ErrorBody =
            serde_json::from_value(serde_json::json!({"code": "a_new_code", "message": "m"}))
                .unwrap();
        assert_eq!(refusal(&unknown), "refused");
    }
}
