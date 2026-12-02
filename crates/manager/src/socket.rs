//! The client end of a node's control socket (`docs/nfx/control.md`): one connection, one
//! request at a time, a reply read only after its length is known to be within the limit.
//!
//! Before connecting it checks what the node checks: the socket's directory is this user's
//! and closed to everyone else, and the socket is this user's. After connecting, the process
//! at the other end must run as this user too. A remote node reached through `ssh -L` passes
//! that check by its local end (the ssh client): what it sends is still hostile, and the
//! window treats it so ([`crate::text`]).

use std::fmt;
use std::io::{Read as _, Write as _};
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::proto::{self, Call, ErrorBody, ErrorCode, Hello, HelloOk, Reply, Request};
use crate::text;

/// How long a request may wait for its reply. `publish` waits on relays and `settings.set`
/// restarts the node, so this is well above the protocol's per-frame limit.
pub const REPLY: Duration = Duration::from_secs(60);

/// Why a request got no answer.
#[derive(Debug)]
pub enum Error {
    /// The socket is somewhere another user could reach (why).
    Place(String),
    /// Connecting, reading or writing failed.
    Io(std::io::Error),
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
}

impl Client {
    /// Connect to the socket at `path` and say `hello`.
    pub fn connect(path: &Path) -> Result<Self, Error> {
        check_place(path)?;
        let stream = UnixStream::connect(path)?;
        let peer = rustix::net::sockopt::socket_peercred(&stream).map_err(std::io::Error::from)?;
        if peer.uid != rustix::process::geteuid() {
            return Err(Error::Peer);
        }
        stream.set_read_timeout(Some(REPLY))?;
        stream.set_write_timeout(Some(REPLY))?;
        Self::over(stream)
    }

    /// Say `hello` over a stream that is already connected (the checks are the caller's).
    pub fn over(stream: UnixStream) -> Result<Self, Error> {
        let mut c = Self {
            stream,
            next: 1,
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
            client: client_name(),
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
        self.stream.write_all(&frame)?;
        let mut header = [0u8; 4];
        self.stream.read_exact(&mut header)?;
        let len = proto::frame_len(header)
            .map_err(|_| Error::Protocol("a reply that is empty or over the frame limit"))?;
        let mut body = vec![0u8; len];
        self.stream.read_exact(&mut body)?;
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

    /// [`Client::call`], read as the reply type `T`.
    pub fn call_as<T: DeserializeOwned>(&mut self, call: &Call) -> Result<T, Error> {
        let value = self.call(call)?;
        serde_json::from_value(value).map_err(|_| Error::Protocol("a reply of another shape"))
    }
}

/// Refuse a socket another user could have put there: its directory must be a directory
/// (not a symlink) of this user's, closed to group and others, and the socket a socket of
/// this user's. This is what the node checks when it binds.
pub fn check_place(path: &Path) -> Result<(), Error> {
    let refuse = |why: &str| {
        Error::Place(format!(
            "{}: {why}",
            text::line(&path.display().to_string(), text::ADDRESS)
        ))
    };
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
    let s = std::fs::symlink_metadata(path).map_err(|_| refuse("there is no socket there"))?;
    if !s.file_type().is_socket() {
        return Err(refuse("it is not a socket"));
    }
    if s.uid() != me {
        return Err(refuse("the socket belongs to another user"));
    }
    Ok(())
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
                s.read_exact(&mut body).unwrap();
                let request: Request = proto::decode(&body).unwrap();
                if s.write_all(&answer(&request)).is_err() {
                    return;
                }
            }
        });
        path
    }

    fn honest(request: &Request) -> Vec<u8> {
        let reply = match request.method.as_str() {
            "hello" => Reply::ok(request.id, &hello_ok()),
            "list" => Reply::ok(
                request.id,
                &ListOk {
                    rev: 3,
                    unchanged: true,
                    held_bytes: None,
                    cap_bytes: None,
                    videos: None,
                    truncated: false,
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
        let list: ListOk = c.call_as(&Call::List(List { rev: Some(2) })).unwrap();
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
                |r| proto::encode(&Reply::ok(r.id, &"not a hello")).unwrap(),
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
