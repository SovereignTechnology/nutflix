//! The node's end of the control socket (`docs/nfx/control.md` §1 to §3).
//!
//! What is decided here, before a request reaches the node:
//! - **Where.** A pathname Unix socket, mode 0600, in a directory of mode 0700 that this
//!   user owns ([`crate::private::dir`]). Never TCP. A node that lets another user in
//!   names a group they are in: the directory is then 0710 and the socket 0660, both in
//!   that group, so its members may reach the socket and list nothing.
//! - **One node.** A lock file in that directory is held for the listener's life. A second
//!   node fails to take it and stops; it never removes the first one's socket, nor changes
//!   the directory. A socket file left there is removed only when nothing is bound to it.
//!   The directory is given to the group last, once the socket is ready: a start that
//!   fails, or is killed, before then leaves the directory as it found it.
//! - **Who.** The peer's uid, read from the kernel on each connection, must be the node's
//!   own or one the operator allowed. Anyone else, a member of the group among them, is
//!   closed without a reply.
//! - **How much.** Two connections; a frame of 1 byte to 256 KiB, whole within 10 s of its
//!   first byte; a connection that sends nothing for 30 s is closed, but the 30 s do not
//!   run while the node answers it; 20 requests in any one second.
//! - **In what order.** `hello` first, with the version this node speaks; then one request
//!   at a time, answered in the order they came.
//! - **To the end.** A request the node has begun is finished, even if its connection ends
//!   first or the server is stopped: a change is never left half done.
//!
//! Everything else is the [`Handler`]'s.

use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::fs::{File, TryLockError};
use std::future::Future;
use std::os::fd::{AsFd, AsRawFd as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rustix::fs::{AtFlags, FileType, Gid, Mode, OFlags};
use serde::Serialize;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Semaphore, watch};
use tokio::time::{timeout, timeout_at};

use super::proto::{
    self, Call, Class, Done, ErrorBody, ErrorCode, HelloOk, PublishStatusOk, Reply, Request, cap,
};
use crate::{Error, Result};

/// The lock file's name, beside the socket.
const LOCK_NAME: &str = "control.lock";
/// The longest socket path Linux takes (`sun_path` is 108 bytes with its final NUL).
const SUN_PATH_MAX: usize = 107;

/// What a [`Handler`] answers a call with: the result as a JSON object, or why not.
pub type Answer = core::result::Result<serde_json::Value, ErrorBody>;

/// `result` as an [`Answer`]. A result that does not write as one JSON object naming each
/// member once is never sent (the far end would refuse it): it is `internal` instead.
pub fn answer<T: Serialize>(result: &T) -> Answer {
    // `Reply::ok` reads the written bytes back as the far end will.
    match Reply::ok(0, result) {
        Reply {
            result: Some(value),
            error: None,
            ..
        } => Ok(value),
        _ => Err(ErrorBody::new(ErrorCode::Internal)),
    }
}

/// The node behind the socket.
///
/// The server has already checked the peer, the frame, the request's shape and every
/// length (`Call::parse`), and has answered `hello` and `shutdown` itself. What is left
/// is what only the node can decide: whether an address, a URL or an npub is valid, and
/// what to do.
///
/// Each call runs as a task of its own, to its end, even when the client that asked has
/// gone: a call is never cut off part way. So does `hello`. A call or a `hello` that panics
/// is answered `internal`. The server sets it no deadline, so a call that
/// never ends holds one of the two connections for good and [`Listener::serve`] never
/// returns: every wait on the network is the handler's to bound.
///
/// A refusal goes out as its code and that code's fixed text, never the handler's
/// `message`, and with its `field` only when that names a parameter or setting of the
/// protocol ([`proto::FIELDS`], §3).
pub trait Handler: Send + Sync + 'static {
    /// What `hello` reports: the node's key, capabilities, pinned settings and namespaces.
    /// The server sets the protocol version, the node's version and the `shutdown`
    /// capability.
    fn hello(&self) -> impl Future<Output = HelloOk> + Send;

    /// Answer `call`, which is never `hello` or `shutdown`, made on the connection `conn`:
    /// a number the server gives each connection it serves, never the same twice while it
    /// runs. What holds on one connection only (a `list`'s revision, §4.3) is kept by it.
    fn call(&self, conn: u64, call: Call) -> impl Future<Output = Answer> + Send;
}

/// Where to listen and whom to let in.
#[derive(Debug, Clone)]
pub struct Options {
    /// The socket's absolute path. Its directory is made (mode 0700, or 0710 with
    /// [`Options::group`]) if it is not there.
    pub path: PathBuf,
    /// Uids let in beside the node's own, for a node that runs as a service account
    /// (`--control-allow-uid`). Root is let in only when named here, or when the node is
    /// root.
    pub allow_uids: Vec<u32>,
    /// The group (a gid) whose members may reach the socket (`--control-group`): the
    /// directory is then 0710 and the socket 0660, both in this group. Required when
    /// [`Options::allow_uids`] names a user other than root and the node's own, who could
    /// not reach the socket otherwise. Its members are still let in only by uid.
    pub group: Option<u32>,
    /// Whether a client may stop the node with `shutdown`.
    pub allow_shutdown: bool,
}

#[derive(Debug, Clone, Copy)]
struct Limits {
    connections: usize,
    idle: Duration,
    frame: Duration,
    per_sec: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            connections: proto::MAX_CONNECTIONS,
            idle: Duration::from_secs(proto::IDLE_SECS),
            frame: Duration::from_secs(proto::FRAME_SECS),
            per_sec: proto::MAX_PER_SEC,
        }
    }
}

/// A bound control socket.
#[derive(Debug)]
pub struct Listener {
    listener: UnixListener,
    path: PathBuf,
    /// The directory checked at bind, held open: the lock, the bind (through `/proc`), the
    /// socket's mode and group, the directory's grant to the group, and the socket's removal
    /// all work in it, never by the path, which may lead elsewhere since.
    dir: crate::private::Private,
    /// The socket's name in `dir`.
    name: OsString,
    /// Held for the listener's life, and by any copy [`Listener::lock`] gave: one node for a
    /// control directory.
    lock: File,
    own_uid: u32,
    allow_uids: Vec<u32>,
    allow_shutdown: bool,
    quit: watch::Sender<bool>,
    limits: Limits,
}

impl Listener {
    /// Check the options and the directory, take the lock, clear a dead node's socket, bind,
    /// and only then give the directory to the group. Call it inside a tokio runtime.
    pub fn bind(options: Options) -> Result<Self> {
        let Options {
            path,
            allow_uids,
            group,
            allow_shutdown,
        } = options;
        let refuse = |why: &str| Error::Config(format!("--control {}: {why}", path.display()));
        if !path.is_absolute() {
            return Err(refuse("give an absolute path"));
        }
        let name_it = "name a socket file inside a directory, by a path that ends in its name";
        // As spelled, before `Path` splits it: `sock/` and `sock/.` split into `sock` in its
        // directory, and the socket would be bound as `sock`, but a client that connects by
        // the spelling given looks for a directory named `sock` and never reaches it.
        let spelled = path.as_os_str().as_bytes();
        if spelled.ends_with(b"/") || spelled.ends_with(b"/.") {
            return Err(refuse(name_it));
        }
        let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
            return Err(refuse(name_it));
        };
        let name = name.to_owned();
        if path.as_os_str().len() > SUN_PATH_MAX {
            return Err(refuse("the path is too long for a Unix socket (107 bytes)"));
        }
        let own_uid = rustix::process::geteuid().as_raw();
        // Root reaches any socket, and the node's own user reaches its own. Anyone else
        // reaches it only through its group: without one, the node would seem to serve a
        // user who can never connect.
        if group.is_none() && allow_uids.iter().any(|&uid| uid != 0 && uid != own_uid) {
            return Err(refuse(
                "--control-allow-uid names another user, who can reach the socket only \
                 through its group: name a group they are in with --control-group",
            ));
        }
        // From here on everything works in the directory checked, held open, and follows no
        // symlink: a directory put at the same path since (by whoever can write to its
        // parent) is never used.
        let dir = crate::private::open(dir, "control directory", group)?;
        // Linux has no `bindat`: the socket is bound, and an old one tried, by a path that
        // leads to the directory held.
        let at = held_path(&dir, &name).map_err(|why| refuse(&why))?;

        // A flock needs no write access, so the lock is opened for reading: a lock file left
        // 0400 by a start killed before it set the mode below (under a umask that takes the
        // owner's write, 0200) still opens, and is set right this time. One left 0200 (a
        // umask that takes the owner's read) opens for writing. NONBLOCK: a FIFO here opens
        // at once instead of waiting, and is then refused as not a regular file. It has no
        // effect on a regular file or its lock.
        let open_lock = |access: OFlags| {
            rustix::fs::openat(
                &dir,
                LOCK_NAME,
                access | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::RUSR | Mode::WUSR,
            )
        };
        let lock = match open_lock(OFlags::RDONLY) {
            Err(rustix::io::Errno::ACCESS) => open_lock(OFlags::WRONLY),
            opened => opened,
        }
        .map_err(|e| {
            if e == rustix::io::Errno::ACCESS {
                refuse("its control.lock cannot be opened; chmod 600 it")
            } else {
                io(e)
            }
        })?;
        let lock = File::from(lock);
        if !FileType::from_raw_mode(rustix::fs::fstat(&lock).map_err(io)?.st_mode).is_file() {
            return Err(refuse("its control.lock is not a regular file"));
        }
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                return Err(refuse("another node holds this control socket"));
            }
            Err(TryLockError::Error(e)) => return Err(e.into()),
        }
        // Made under a umask that takes the owner's read or write, the lock is 0200 or 0400.
        // Set by the node that holds it, so a start refused above changes nothing.
        let st = rustix::fs::fstat(&lock).map_err(io)?;
        if st.st_mode & 0o7777 != 0o600 {
            rustix::fs::fchmod(&lock, Mode::from_raw_mode(0o600)).map_err(io)?;
        }
        // The lock is ours, so no node is listening on a socket file left here. Something
        // that takes no lock still may: the file is removed only when it is this user's
        // and nothing is bound to it. Anything that is not a socket is not ours to remove.
        match rustix::fs::statat(&dir, &name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) if FileType::from_raw_mode(st.st_mode).is_socket() => {
                if st.st_uid != own_uid {
                    return Err(refuse("is another user's socket"));
                }
                if !unbound(&at) {
                    return Err(refuse(
                        "is a socket that may still be in use; stop what listens on it, \
                         or remove it",
                    ));
                }
                rustix::fs::unlinkat(&dir, &name, AtFlags::empty()).map_err(io)?;
            }
            Ok(_) => return Err(refuse("exists and is not a socket")),
            Err(rustix::io::Errno::NOENT) => {}
            Err(e) => return Err(io(e)),
        }
        // Bound in the directory as it was checked. It is given to the group last, once the
        // socket is ready: a start that fails, or is killed, before then leaves it as it was.
        let socket = UnixListener::bind(&at)?;
        let (quit, _) = watch::channel(false);
        // Built at once, so a failure below removes the socket (see `Drop`), while the lock
        // is still held.
        let listener = Self {
            listener: socket,
            path,
            dir,
            name,
            lock,
            own_uid,
            allow_uids,
            allow_shutdown,
            quit,
            limits: Limits::default(),
        };
        listener.finish(group)?;
        // Last. It checks the directory again, and if it fails part way it puts the group
        // back, or says that it could not.
        listener.dir.grant()?;
        Ok(listener)
    }

    /// Make sure the socket at its name is the one just bound, then give it its mode and
    /// group.
    fn finish(&self, group: Option<u32>) -> Result<()> {
        let (dir, name) = (&self.dir, &self.name);
        // What is changed below must be the socket just made.
        match rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) if FileType::from_raw_mode(st.st_mode).is_socket() => {}
            _ => {
                return Err(Error::Config(format!(
                    "--control {}: the socket was not made in its directory",
                    self.path.display()
                )));
            }
        }
        // The directory already keeps out everyone it should; this is the second lock.
        // Closed to all but this user first, then given to the group.
        rustix::fs::chmodat(dir, name, Mode::from_raw_mode(0o600), AtFlags::empty()).map_err(io)?;
        if let Some(gid) = group {
            let gid = Some(Gid::from_raw(gid));
            rustix::fs::chownat(dir, name, None, gid, AtFlags::SYMLINK_NOFOLLOW).map_err(io)?;
            rustix::fs::chmodat(dir, name, Mode::from_raw_mode(0o660), AtFlags::empty())
                .map_err(io)?;
        }
        Ok(())
    }

    /// The socket's path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The lock on the control directory, as another descriptor: the lock is held until the
    /// listener and every such copy are gone. A node that keeps one until its process exits
    /// keeps a second node off the directory while it still writes, after it stopped
    /// serving.
    pub fn lock(&self) -> std::io::Result<File> {
        self.lock.try_clone()
    }

    /// Turns true once a client's `shutdown` has been answered. The node watches it and
    /// shuts down as it does on SIGTERM.
    pub fn quit(&self) -> watch::Receiver<bool> {
        self.quit.subscribe()
    }

    /// Serve connections until `stop` turns true (or its sender is gone).
    ///
    /// Then a connection waiting for its next request is closed at once, and one whose
    /// request is being answered is answered first. This returns when every request
    /// begun has been finished, and the socket file is removed then. A caller that cannot
    /// wait that long puts a timeout on it: the requests still running go on as tasks of
    /// their own.
    pub async fn serve<H: Handler>(self, handler: Arc<H>, mut stop: watch::Receiver<bool>) {
        let slots = Arc::new(Semaphore::new(self.limits.connections));
        let shared = Arc::new(Shared {
            allow_shutdown: self.allow_shutdown,
            quit: self.quit.clone(),
            limits: self.limits,
            next_conn: AtomicU64::new(1),
        });
        loop {
            tokio::select! {
                () = stopped(&mut stop) => break,
                accepted = self.listener.accept() => {
                    let Ok((stream, _)) = accepted else {
                        // Out of descriptors, most likely: do not spin on it.
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    };
                    if !self.admits(&stream) {
                        continue; // dropped: closed without a reply
                    }
                    let Ok(slot) = Arc::clone(&slots).try_acquire_owned() else {
                        continue; // over the limit: closed without a reply
                    };
                    let handler = Arc::clone(&handler);
                    let shared = Arc::clone(&shared);
                    let mut stop = stop.clone();
                    tokio::spawn(async move {
                        let _slot = slot;
                        connection(stream, &handler, &shared, &mut stop).await;
                    });
                }
            }
        }
        // Every slot back is every connection over, and with it every request it began.
        // Until then a new connection is closed without a reply.
        let all = u32::try_from(self.limits.connections).unwrap_or(u32::MAX);
        let drained = slots.acquire_many(all);
        tokio::pin!(drained);
        loop {
            tokio::select! {
                _ = &mut drained => break,
                accepted = self.listener.accept() => {
                    if accepted.is_err() {
                        // As above: do not spin while requests finish.
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
            }
        }
    }

    fn admits(&self, stream: &UnixStream) -> bool {
        stream
            .peer_cred()
            .is_ok_and(|peer| permitted(peer.uid(), self.own_uid, &self.allow_uids))
    }

    #[cfg(test)]
    fn with_limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        // The lock is still held here, so the socket of this name in the directory checked
        // is this listener's. Never by the path: a directory put there since may hold
        // another node's socket.
        let _ = rustix::fs::unlinkat(&self.dir, &self.name, AtFlags::empty());
    }
}

fn io(e: rustix::io::Errno) -> Error {
    Error::Io(e.into())
}

/// `name` in `dir`, by a path that leads to the directory held whatever is at its own path
/// now: the directory's descriptor in `/proc`. Or why there is none.
fn held_path(dir: &impl AsFd, name: &OsStr) -> core::result::Result<PathBuf, String> {
    let fd = PathBuf::from(format!("/proc/self/fd/{}", dir.as_fd().as_raw_fd()));
    let held = rustix::fs::fstat(dir).map_err(|e| e.to_string())?;
    // It leads to the directory held only where /proc is procfs.
    match rustix::fs::stat(&fd) {
        Ok(st) if (st.st_dev, st.st_ino) == (held.st_dev, held.st_ino) => {}
        _ => {
            return Err(
                "cannot reach its directory through /proc/self/fd: is /proc mounted?".into(),
            );
        }
    }
    let path = fd.join(name);
    if path.as_os_str().len() > SUN_PATH_MAX {
        let room = SUN_PATH_MAX - (fd.as_os_str().len() + 1);
        return Err(format!(
            "the socket's file name is too long: at most {room} bytes"
        ));
    }
    Ok(path)
}

/// Whether no socket is bound to the socket file at `path`, so that removing it takes no
/// one's name. A datagram `connect` asks the kernel without reaching whoever listens there,
/// and never waits: it is refused with `ECONNREFUSED` only when nothing is bound to the
/// file. A socket bound there, of any type and listening or not, answers otherwise; so does
/// a file that cannot be tried, and that is not removed either.
fn unbound(path: &Path) -> bool {
    std::os::unix::net::UnixDatagram::unbound()
        .and_then(|probe| probe.connect(path))
        .is_err_and(|e| e.kind() == std::io::ErrorKind::ConnectionRefused)
}

/// Whether a peer with `uid` may use the socket of a node running as `own`.
fn permitted(uid: u32, own: u32, allowed: &[u32]) -> bool {
    uid == own || allowed.contains(&uid)
}

async fn stopped(stop: &mut watch::Receiver<bool>) {
    // An error is the sender gone: nobody can stop the server any more, so it stops.
    let _ = stop.wait_for(|stop| *stop).await;
}

/// Whether [`stopped`] would return now.
fn is_stopped(stop: &watch::Receiver<bool>) -> bool {
    let stopped = *stop.borrow();
    stopped || stop.has_changed().is_err()
}

struct Shared {
    allow_shutdown: bool,
    quit: watch::Sender<bool>,
    limits: Limits,
    /// The number the next connection is given ([`Handler::call`]).
    next_conn: AtomicU64,
}

/// The requests a connection made in the last second: more than `per_sec` in any one
/// second are refused, wherever the second starts. A refused request does not count.
struct Rate {
    per_sec: usize,
    served: VecDeque<Instant>,
}

impl Rate {
    fn new(per_sec: u32) -> Self {
        let per_sec = per_sec as usize;
        Self {
            per_sec,
            served: VecDeque::with_capacity(per_sec),
        }
    }

    /// Whether a request that came at `now` may be served; if so it counts from now on.
    fn admit(&mut self, now: Instant) -> bool {
        while self
            .served
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) >= Duration::from_secs(1))
        {
            self.served.pop_front();
        }
        if self.served.len() >= self.per_sec {
            return false;
        }
        self.served.push_back(now);
        true
    }
}

/// What came in while a connection waited.
enum Incoming {
    /// A whole frame's body.
    Frame(Vec<u8>),
    /// A header announcing a length outside 1 to [`proto::MAX_FRAME`].
    OutOfLimits,
    /// Nothing more: the client left, was too slow or too quiet, or the server stopped.
    Closed,
}

/// One connection: frames in, one reply for each, in order.
async fn connection<H: Handler>(
    mut stream: UnixStream,
    handler: &Arc<H>,
    shared: &Shared,
    stop: &mut watch::Receiver<bool>,
) {
    let limits = shared.limits;
    let conn = shared.next_conn.fetch_add(1, Ordering::Relaxed);
    let mut greeted = false;
    let mut rate = Rate::new(limits.per_sec);
    loop {
        // Waiting: the only time the idle limit runs, and the only time a stop cuts in.
        // Biased, so a stop is looked at before the socket each time this is polled: a stop
        // already made when a request could be read wins over it. A stop is ordered at that
        // poll, not when it is sent: one sent while the frame is read is caught by the look
        // below, and one sent after that comes after the request, which is then finished.
        let incoming = tokio::select! {
            biased;
            () = stopped(stop) => Incoming::Closed,
            incoming = next_frame(&mut stream, limits) => incoming,
        };
        let body = match incoming {
            Incoming::Frame(body) => body,
            Incoming::OutOfLimits => {
                // Said before the body is read; the connection cannot be resynchronised.
                let reply = Reply::err(0, ErrorCode::TooLarge);
                let _ = send(&mut stream, &reply, limits.frame).await;
                return;
            }
            Incoming::Closed => return,
        };
        // A stop made while the frame was read: closed, and the request never begun.
        if is_stopped(stop) {
            return;
        }
        // Answering: no limit runs and nothing cuts in, so a request begun is finished.
        let (reply, quit) = if rate.admit(Instant::now()) {
            respond(conn, &body, &mut greeted, handler, shared).await
        } else {
            let id = proto::decode::<Request>(&body).map_or(0, |r| r.id);
            (Reply::err(id, ErrorCode::RateLimited), false)
        };
        let sent = send(&mut stream, &reply, limits.frame).await;
        // A `shutdown` begun is finished like any other request: the node is told even
        // when the client left before its answer could be written.
        if quit {
            shared.quit.send_replace(true);
            return;
        }
        if !sent {
            return;
        }
    }
}

/// The next frame. The idle limit runs until its first byte comes; from then the whole
/// frame, header and body, must come within the frame limit. Each is a deadline that a
/// read past it misses, however soon the read found its bytes ([`read_by`]).
async fn next_frame(stream: &mut UnixStream, limits: Limits) -> Incoming {
    let mut header = [0u8; 4];
    let idle_by = tokio::time::Instant::now() + limits.idle;
    if !read_by(stream, &mut header[..1], idle_by).await {
        return Incoming::Closed;
    }
    let by = tokio::time::Instant::now() + limits.frame;
    if !read_by(stream, &mut header[1..], by).await {
        return Incoming::Closed;
    }
    // Empty or over the limit: both outside it (§2).
    let Ok(len) = proto::frame_len(header) else {
        return Incoming::OutOfLimits;
    };
    let mut body = vec![0u8; len];
    if !read_by(stream, &mut body, by).await {
        return Incoming::Closed;
    }
    Incoming::Frame(body)
}

/// Whether `buf` was read whole by `by`. A timeout lets a read that finds what it needs at
/// its first look finish whatever the time, so the clock is read again after it: a read
/// that ended past `by` is not taken.
async fn read_by(stream: &mut UnixStream, buf: &mut [u8], by: tokio::time::Instant) -> bool {
    matches!(timeout_at(by, stream.read_exact(buf)).await, Ok(Ok(_)))
        && tokio::time::Instant::now() <= by
}

/// The reply to one frame, and whether the node is to shut down once it is sent.
async fn respond<H: Handler>(
    conn: u64,
    body: &[u8],
    greeted: &mut bool,
    handler: &Arc<H>,
    shared: &Shared,
) -> (Reply, bool) {
    let Ok(request) = proto::decode::<Request>(body) else {
        return (Reply::err(0, ErrorCode::BadRequest), false);
    };
    let id = request.id;
    // Before `hello`, anything else is `bad_request`, whatever it is: an unknown method
    // or a refused value among them.
    if !*greeted && request.method != "hello" {
        return (Reply::err(id, ErrorCode::BadRequest), false);
    }
    let call = match Call::parse(request) {
        Ok(call) => call,
        Err(e) => return (Reply::err_with(id, e), false),
    };
    match call {
        Call::Hello(hello) => {
            if hello.proto != proto::PROTO {
                let mut e = ErrorBody::new(ErrorCode::UnsupportedVersion);
                e.proto = Some(proto::PROTO);
                return (Reply::err_with(id, e), false);
            }
            // A task of its own, as a call is: a handler that panics here is answered
            // `internal`, and the connection is not greeted.
            let asked = Arc::clone(handler);
            // A `hello` the node fails to answer greets nobody (§4.1), a connection greeted
            // before among them: what follows is `bad_request` until one is answered.
            let Ok(mut ok) = tokio::spawn(async move { asked.hello().await }).await else {
                // Its cause is on stderr already.
                crate::status!("control: hello: {}", ErrorCode::Internal.text());
                *greeted = false;
                return (Reply::err(id, ErrorCode::Internal), false);
            };
            ok.proto = proto::PROTO;
            ok.version = env!("CARGO_PKG_VERSION").to_owned();
            ok.caps.retain(|c| c != cap::SHUTDOWN);
            if shared.allow_shutdown {
                ok.caps.push(cap::SHUTDOWN.to_owned());
            }
            let reply = Reply::ok(id, &ok);
            // Only a reply that goes out as it is greets: one too large for a frame would be
            // sent as `internal` (see `send`), and a client told that is not greeted.
            if reply.error.is_some() || proto::encode(&reply).is_err() {
                *greeted = false;
                return (Reply::err(id, ErrorCode::Internal), false);
            }
            if !*greeted {
                match client_name(&hello.client) {
                    Some(name) => crate::status!("control: hello from \"{name}\""),
                    None => crate::status!("control: hello from a client whose name is not logged"),
                }
            }
            *greeted = true;
            (reply, false)
        }
        Call::Shutdown => {
            if shared.allow_shutdown {
                crate::status!("control: shutdown: ok");
                (Reply::ok(id, &Done {}), true)
            } else {
                crate::status!("control: shutdown: {}", ErrorCode::Denied.text());
                (Reply::err(id, ErrorCode::Denied), false)
            }
        }
        call => {
            let method = call.method();
            let change = call.class() != Class::Read;
            // A task of its own: it runs to its end whatever becomes of this connection,
            // and its log line is written when it ends.
            let handler = Arc::clone(handler);
            let task = tokio::spawn(async move {
                let about = change.then(|| subject(&call));
                let reply = reply_to(id, method, handler.call(conn, call).await);
                // Here, so it is written even when the client has gone.
                if let Some(about) = about {
                    crate::status!("{}", change_line(method, about, &reply));
                }
                reply
            });
            let reply = task.await.unwrap_or_else(|_| {
                // The handler panicked; its cause is on stderr already.
                crate::status!("control: {method}: {}", ErrorCode::Internal.text());
                Reply::err(id, ErrorCode::Internal)
            });
            (reply, false)
        }
    }
}

/// A handler's answer to `method` as the client is told it: a result that is an object as
/// it is, a refusal as [`refusal`] rebuilds it, and any other result `internal` (§3: a result
/// is an object). A `publish.status` that reports a refused `publish` carries that refusal
/// again, and is rebuilt the same way ([`replayed`]).
fn reply_to(id: u32, method: &str, answer: Answer) -> Reply {
    match answer {
        Ok(value @ serde_json::Value::Object(_)) if method == "publish.status" => {
            replayed(id, value)
        }
        Ok(value @ serde_json::Value::Object(_)) => Reply {
            id,
            result: Some(value),
            error: None,
        },
        Ok(_) => Reply::err(id, ErrorCode::Internal),
        Err(e) => Reply::err_with(id, refusal(e)),
    }
}

/// A `publish.status` result as it is sent. Running, or the `publish`'s result: as the
/// handler wrote it, once it reads as one of the three forms (§4.9), which a client checks
/// too. The `publish`'s refusal: rebuilt as [`refusal`] rebuilds one sent directly, so it
/// says no more than that refusal did: its code (`internal` for one only the server gives),
/// its `field` only by a name of the protocol, and nothing else. Anything in none of the
/// three forms is `internal`.
fn replayed(id: u32, status: serde_json::Value) -> Reply {
    if status.get("error").is_none() {
        // Read as a client reads it: running with a result, or neither running nor with a
        // whole result, is none of the three.
        return match serde_json::from_value::<PublishStatusOk>(status.clone()) {
            Ok(_) => Reply {
                id,
                result: Some(status),
                error: None,
            },
            Err(_) => Reply::err(id, ErrorCode::Internal),
        };
    }
    let Ok(PublishStatusOk {
        error: Some(code),
        field,
        ..
    }) = serde_json::from_value::<PublishStatusOk>(status)
    else {
        return Reply::err(id, ErrorCode::Internal);
    };
    let e = refusal(ErrorBody {
        field,
        ..ErrorBody::new(code)
    });
    let status = PublishStatusOk {
        running: false,
        a: None,
        relays: None,
        error: Some(e.code),
        field: e.field,
    };
    Reply::ok(id, &status)
}

/// A change's log line: the method, what it was about, and its outcome as the client is
/// told it.
fn change_line(method: &str, about: String, reply: &Reply) -> String {
    let (about, outcome) = match &reply.error {
        Some(e) => (about, e.code.text()),
        // A result too large for one frame goes out as `internal` (see `send`).
        None if proto::encode(reply).is_err() => (about, ErrorCode::Internal.text()),
        None if about.is_empty() => (made(reply), "ok"),
        None => (about, "ok"),
    };
    format!("control: {method}{about}: {outcome}")
}

/// A handler's refusal as it is sent (§3): its code with that code's fixed text, and the
/// field it names only when that is a parameter or a setting of the protocol. Whatever else
/// a handler put in it (a value the client sent, a path, a key) never leaves the node.
fn refusal(e: ErrorBody) -> ErrorBody {
    let code = match e.code {
        // Only the server answers a version, and `unknown` is not a code a node sends.
        ErrorCode::UnsupportedVersion | ErrorCode::Unknown => ErrorCode::Internal,
        code => code,
    };
    ErrorBody {
        field: e.field.filter(|f| proto::FIELDS.contains(&f.as_str())),
        ..ErrorBody::new(code)
    }
}

/// What a change is about, for its log line: a video's address or the names of the
/// settings. Nothing else a client sent is logged.
fn subject(call: &Call) -> String {
    match call {
        Call::Add(v) | Call::Pause(v) | Call::Resume(v) => address(&v.a),
        Call::Remove(r) => {
            let files = if r.delete_files { " and its files" } else { "" };
            format!("{}{files}", address(&r.a))
        }
        Call::SettingsSet(set) => {
            let s = &set.settings;
            let names: Vec<&str> = [
                s.relays.as_ref().map(|_| proto::setting::RELAYS),
                s.iroh_relays.as_ref().map(|_| proto::setting::IROH_RELAYS),
                s.cap_bytes.map(|_| proto::setting::CAP_BYTES),
                s.seeding.map(|_| proto::setting::SEEDING),
            ]
            .into_iter()
            .flatten()
            .collect();
            format!(" {}", names.join(","))
        }
        _ => String::new(),
    }
}

/// The address a change made, for the log line of one whose request names none (`publish`
/// replies with the new video's address). Never a key: `key.create`'s npub is not logged.
fn made(reply: &Reply) -> String {
    match reply.result.as_ref().and_then(|r| r.get("a")) {
        Some(serde_json::Value::String(a)) => address(a),
        _ => String::new(),
    }
}

/// ` <namespace>:<video-id>` for a log line when `a` is a video's address, and nothing when
/// it is not. A client's `a` is only a string up to here: what a user pasted by mistake (a
/// secret key in hex, as a key file holds it, or an nsec) is never written to the log.
///
/// Nor is the creator: it is checked only to be 64 hex digits, which a secret key in hex
/// is too, and a handler's address is no better known. Nor is an address that holds a key
/// where the rest of it is: a video id may be a whole nsec, and a network may begin one.
/// Both are checked as a `hello`'s client name is ([`proto::holds_key`]).
pub(super) fn address(a: &str) -> String {
    match nfx_proto::beacon::parse_a_tag(a) {
        Ok((_creator, video))
            if !proto::holds_key(video.namespace().network())
                && !proto::holds_key(video.video_id()) =>
        {
            format!(" {video}")
        }
        _ => String::new(),
    }
}

/// A `hello`'s client name as it is logged, or `None` when it is not: only a name of the
/// form `nutflix-manager/0.1.0` is. That is a name of 1 to 32 characters of `a-z`, `0-9` and
/// `-`, starting with a letter, then optionally `/` and a version of 1 to 24 characters of
/// `a-z`, `0-9`, `.`, `+` and `-`. Nothing a client sends beyond that reaches the log: no
/// line of its own, no escape, and no key (64 hex digits fit neither part). A name that
/// holds a key whole was already refused (`Call::check`).
fn client_name(s: &str) -> Option<&str> {
    let (name, version) = match s.split_once('/') {
        Some((name, version)) => (name, Some(version)),
        None => (s, None),
    };
    let name_ok = (1..=32).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    let version_ok = version.is_none_or(|v| {
        (1..=24).contains(&v.len())
            && v.bytes().all(|b| {
                b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'+' | b'-')
            })
    });
    (name_ok && version_ok).then_some(s)
}

async fn send(stream: &mut UnixStream, reply: &Reply, within: Duration) -> bool {
    let frame = match proto::encode(reply) {
        Ok(frame) => frame,
        // A result too large for one frame: say that the node failed, not nothing.
        Err(_) => match proto::encode(&Reply::err(reply.id, ErrorCode::Internal)) {
            Ok(frame) => frame,
            Err(_) => return false,
        },
    };
    matches!(timeout(within, stream.write_all(&frame)).await, Ok(Ok(())))
}

#[cfg(test)]
mod tests {
    use std::fs::Permissions;
    use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _, PermissionsExt as _};
    use std::sync::Mutex;

    use super::proto::{
        List, ListOk, Lookup, PublishStatus, Remove, SettingsPatch, SettingsSet, StatusOk, VideoRef,
    };
    use super::*;

    const A: &str = concat!(
        "38504:abababababababababababababababababababababababababababababababab",
        ":nfx:testnet:1:big-buck-bunny",
    );
    /// [`A`] as a log line writes it: without its creator.
    const LOGGED: &str = "nfx:testnet:1:big-buck-bunny";

    #[derive(Default)]
    struct Fake {
        /// The methods called, as each begins.
        calls: Mutex<Vec<&'static str>>,
        /// The methods called, as each ends.
        finished: Mutex<Vec<&'static str>>,
        /// How long a `pause` takes.
        slow: Duration,
        /// Whether its `hello` is too large for a frame.
        huge_hello: bool,
        /// Whether its `hello` panics.
        failing_hello: bool,
        /// Whether every `hello` after the first panics, or is too large for a frame.
        failing_again: Option<Failing>,
        /// How many `hello`s it answered.
        hellos: std::sync::atomic::AtomicUsize,
        /// The connection of each call.
        conns: Mutex<Vec<u64>>,
    }

    #[derive(Debug, Clone, Copy)]
    enum Failing {
        Panics,
        TooLarge,
    }

    impl Handler for Fake {
        async fn hello(&self) -> HelloOk {
            assert!(!self.failing_hello, "a hello that fails");
            let again = self.hellos.fetch_add(1, Ordering::Relaxed) > 0;
            let failing = if again { self.failing_again } else { None };
            assert!(
                !matches!(failing, Some(Failing::Panics)),
                "a second hello that fails"
            );
            let mut namespaces = vec!["nfx:testnet:1".to_owned()];
            if self.huge_hello || matches!(failing, Some(Failing::TooLarge)) {
                namespaces.resize(proto::MAX_FRAME / 8, "x".repeat(16));
            }
            HelloOk {
                // A handler that claims `shutdown` does not get it unless the operator did.
                caps: vec![cap::LIBRARY.to_owned(), cap::SHUTDOWN.to_owned()],
                namespaces,
                ..HelloOk::default()
            }
        }

        async fn call(&self, conn: u64, call: Call) -> Answer {
            let method = call.method();
            self.calls.lock().unwrap().push(method);
            self.conns.lock().unwrap().push(conn);
            let result = match call {
                Call::Status => answer(&StatusOk {
                    seeding: 12,
                    ..StatusOk::default()
                }),
                Call::Add(_) => Err(ErrorBody::new(ErrorCode::OverCap)),
                // A result that does not fit a frame.
                Call::List(_) => answer(&ListOk {
                    rev: 1,
                    videos: Some(
                        (0..3000)
                            .map(|i| proto::Video {
                                a: format!("{A}{i}"),
                                title: "t".repeat(proto::limit::TITLE),
                                state: proto::State::Seeding,
                                detail: None,
                                paused: false,
                                reasons: vec![],
                                size: 0,
                                held: 0,
                                received: 0,
                                seeders: 0,
                                added_at: 0,
                            })
                            .collect(),
                    ),
                    ..ListOk::default()
                }),
                Call::Pause(_) => {
                    tokio::time::sleep(self.slow).await;
                    answer(&Done {})
                }
                // A result that is not an object.
                Call::Routes(_) => Ok(serde_json::Value::from(5)),
                Call::Resume(_) => panic!("a handler that fails"),
                // Refusals a careless handler writes: the client's value in the text and in
                // `field`, a version, and a code no node sends.
                Call::Sources(v) => Err(ErrorBody {
                    code: ErrorCode::NotFound,
                    message: format!("no such video: {}", v.a),
                    field: Some(v.a),
                    proto: Some(proto::PROTO),
                }),
                Call::Lookup(_) => Err(ErrorBody::about(ErrorCode::Invalid, "npub")),
                Call::SettingsGet => Err(ErrorBody::new(ErrorCode::Unknown)),
                Call::PublishStatus(_) => Err(ErrorBody {
                    proto: Some(proto::PROTO),
                    ..ErrorBody::new(ErrorCode::UnsupportedVersion)
                }),
                _ => answer(&Done {}),
            };
            self.finished.lock().unwrap().push(method);
            result
        }
    }

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("nutflixd-ctl-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn options(path: &Path) -> Options {
        Options {
            path: path.to_path_buf(),
            allow_uids: vec![],
            group: None,
            allow_shutdown: false,
        }
    }

    struct Running {
        handler: Arc<Fake>,
        stop: watch::Sender<bool>,
        quit: watch::Receiver<bool>,
        task: tokio::task::JoinHandle<()>,
    }

    fn start(listener: Listener) -> Running {
        start_with(listener, Fake::default())
    }

    fn start_with(listener: Listener, fake: Fake) -> Running {
        let handler = Arc::new(fake);
        let (stop, stopping) = watch::channel(false);
        let quit = listener.quit();
        let task = tokio::spawn(listener.serve(Arc::clone(&handler), stopping));
        Running {
            handler,
            stop,
            quit,
            task,
        }
    }

    fn slow(by: Duration) -> Fake {
        Fake {
            slow: by,
            ..Fake::default()
        }
    }

    struct Client(UnixStream);

    impl Client {
        async fn connect(path: &Path) -> Self {
            Self(UnixStream::connect(path).await.unwrap())
        }

        async fn greeted(path: &Path) -> Self {
            let mut c = Self::connect(path).await;
            let reply = c.call(1, &hello()).await.expect("a reply to hello");
            assert!(reply.error.is_none(), "{reply:?}");
            c
        }

        /// A client greeted once the node has a slot for it.
        async fn let_in(path: &Path) -> Self {
            for _ in 0..250 {
                let mut c = Self::connect(path).await;
                // Over the limit it may be closed before or after the write.
                let frame = proto::encode(&Request::new(1, &hello())).unwrap();
                let _ = c.0.write_all(&frame).await;
                if c.reply().await.is_some_and(|r| r.error.is_none()) {
                    return c;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!("never let in");
        }

        async fn write(&mut self, bytes: &[u8]) {
            self.0.write_all(bytes).await.unwrap();
        }

        /// The next reply, or `None` when the node closed the connection.
        async fn reply(&mut self) -> Option<Reply> {
            let mut header = [0u8; 4];
            let read = timeout(Duration::from_secs(5), self.0.read_exact(&mut header)).await;
            read.expect("the node neither replied nor closed").ok()?;
            let mut body = vec![0u8; proto::frame_len(header).unwrap()];
            self.0.read_exact(&mut body).await.ok()?;
            Some(proto::decode(&body).unwrap())
        }

        async fn send(&mut self, id: u32, call: &Call) {
            self.write(&proto::encode(&Request::new(id, call)).unwrap())
                .await;
        }

        async fn call(&mut self, id: u32, call: &Call) -> Option<Reply> {
            self.send(id, call).await;
            self.reply().await
        }

        /// The reply to a frame of `body`, as it is.
        async fn raw(&mut self, body: &[u8]) -> Option<Reply> {
            let mut frame = u32::try_from(body.len()).unwrap().to_be_bytes().to_vec();
            frame.extend(body);
            self.write(&frame).await;
            self.reply().await
        }

        async fn code(&mut self, id: u32, call: &Call) -> ErrorCode {
            let reply = self.call(id, call).await.expect("a reply");
            assert_eq!(reply.id, id);
            reply.error.expect("an error").code
        }
    }

    fn hello() -> Call {
        Call::Hello(proto::Hello {
            proto: proto::PROTO,
            client: "test/1".to_owned(),
        })
    }

    fn video() -> VideoRef {
        VideoRef { a: A.to_owned() }
    }

    fn mode(path: &Path) -> u32 {
        std::fs::symlink_metadata(path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777
    }

    fn gid(path: &Path) -> u32 {
        std::fs::symlink_metadata(path).unwrap().gid()
    }

    /// Wait for `check` to hold, for up to 5 s.
    async fn eventually(what: &str, check: impl Fn() -> bool) {
        for _ in 0..250 {
            if check() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("never: {what}");
    }

    #[tokio::test]
    async fn it_binds_a_private_socket_and_answers_in_order() {
        let dir = scratch("bind").join("ctl");
        let path = dir.join("control.sock");
        let node = start(Listener::bind(options(&path)).unwrap());
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&path), 0o600);
        assert!(
            std::fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_socket()
        );
        assert_eq!(mode(&dir.join(LOCK_NAME)), 0o600);

        let mut c = Client::connect(&path).await;
        let ok: HelloOk = c.call(7, &hello()).await.unwrap().into_result().unwrap();
        assert_eq!(ok.proto, proto::PROTO);
        assert_eq!(ok.version, env!("CARGO_PKG_VERSION"));
        // `shutdown` is the operator's to give, whatever the handler says.
        assert_eq!(ok.caps, [cap::LIBRARY]);
        assert_eq!(ok.namespaces, ["nfx:testnet:1"]);

        let status: StatusOk = c
            .call(8, &Call::Status)
            .await
            .unwrap()
            .into_result()
            .unwrap();
        assert_eq!(status.seeding, 12);
        // A handler's refusal travels as it is.
        assert_eq!(c.code(9, &Call::Add(video())).await, ErrorCode::OverCap);
        // Two requests written at once are answered one after the other.
        let mut both = proto::encode(&Request::new(10, &Call::Status)).unwrap();
        both.extend(proto::encode(&Request::new(11, &Call::Keys)).unwrap());
        c.write(&both).await;
        assert_eq!(c.reply().await.unwrap().id, 10);
        assert_eq!(c.reply().await.unwrap().id, 11);
        assert_eq!(
            *node.handler.calls.lock().unwrap(),
            ["status", "add", "status", "keys"]
        );

        // Stopping drops the connection and removes the socket; the lock file stays.
        node.stop.send_replace(true);
        node.task.await.unwrap();
        assert!(c.reply().await.is_none());
        assert!(!path.exists());
        assert!(dir.join(LOCK_NAME).exists());
    }

    #[tokio::test]
    async fn it_refuses_a_place_that_is_not_private() {
        let d = scratch("place");
        let refusal = |path: &Path| Listener::bind(options(path)).unwrap_err().to_string();

        assert!(refusal(Path::new("relative/control.sock")).contains("absolute path"));
        assert!(refusal(Path::new("/")).contains("inside a directory"));
        let long = d.join("x".repeat(120)).join("control.sock");
        assert!(refusal(&long).contains("too long"));
        // A path that goes on after the socket's name: bound as `sock`, it could not be
        // reached by the spelling given. Refused before anything is made.
        let ctl = d.join("trailing");
        for spelled in ["sock/", "sock/.", "sock/./", "sock/.."] {
            let path = PathBuf::from(format!("{}/{spelled}", ctl.display()));
            let e = refusal(&path);
            assert!(
                e.contains("by a path that ends in its name"),
                "{spelled}: {e}"
            );
        }
        assert!(!ctl.exists());

        // A directory open to others, and a symlink to a good one.
        let open = d.join("open");
        std::fs::create_dir(&open).unwrap();
        std::fs::set_permissions(&open, Permissions::from_mode(0o755)).unwrap();
        assert!(refusal(&open.join("control.sock")).contains("open to group or others"));
        let real = d.join("real");
        crate::private::dir(&real, "test directory", None).unwrap();
        let link = d.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(refusal(&link.join("control.sock")).contains("symlink is refused"));

        // Something that is not a socket at the path is left alone.
        let file = real.join("control.sock");
        std::fs::write(&file, b"mine").unwrap();
        assert!(refusal(&file).contains("is not a socket"));
        assert_eq!(std::fs::read(&file).unwrap(), b"mine");

        // A lock file that is a symlink is not followed: nothing is made where it points.
        let locked = d.join("locked");
        crate::private::dir(&locked, "test directory", None).unwrap();
        let target = d.join("elsewhere");
        std::os::unix::fs::symlink(&target, locked.join(LOCK_NAME)).unwrap();
        assert!(Listener::bind(options(&locked.join("control.sock"))).is_err());
        assert!(std::fs::symlink_metadata(&target).is_err());
    }

    #[tokio::test]
    async fn one_node_holds_a_socket_and_a_dead_one_is_replaced() {
        let path = scratch("one").join("ctl").join("control.sock");
        let first = Listener::bind(options(&path)).unwrap();
        let e = Listener::bind(options(&path)).unwrap_err().to_string();
        assert!(e.contains("another node holds this control socket"), "{e}");
        // The loser removed nothing: the first still answers.
        let node = start(first);
        Client::greeted(&path).await;
        node.stop.send_replace(true);
        node.task.await.unwrap();

        // A node that died without cleaning up leaves its socket file behind.
        let dead = std::os::unix::net::UnixListener::bind(&path).unwrap();
        drop(dead);
        assert!(path.exists());
        let node = start(Listener::bind(options(&path)).unwrap());
        Client::greeted(&path).await;
        node.stop.send_replace(true);
        node.task.await.unwrap();
    }

    #[test]
    fn only_the_node_s_user_and_the_allowed_uids_are_let_in() {
        assert!(permitted(1000, 1000, &[]));
        assert!(!permitted(1001, 1000, &[]));
        assert!(!permitted(0, 1000, &[]), "root is not let in by default");
        assert!(permitted(0, 0, &[]), "a node run as root lets root in");
        assert!(permitted(0, 1000, &[0]));
        assert!(permitted(1001, 1000, &[1001, 1002]));
        assert!(!permitted(1003, 1000, &[1001, 1002]));
    }

    #[tokio::test]
    async fn a_socket_shared_with_a_group_is_0660_in_a_0710_directory_of_that_group() {
        let dir = scratch("group").join("ctl");
        let path = dir.join("control.sock");
        let g = rustix::process::getegid().as_raw();
        let own = rustix::process::geteuid().as_raw();
        let mut shared = options(&path);
        shared.allow_uids = vec![if own == 4242 { 4243 } else { 4242 }];
        shared.group = Some(g);
        let node = start(Listener::bind(shared.clone()).unwrap());
        // Its members may pass through to the socket and list nothing; the lock stays
        // this user's alone.
        assert_eq!((mode(&dir), gid(&dir)), (0o710, g));
        assert_eq!((mode(&path), gid(&path)), (0o660, g));
        assert_eq!(mode(&dir.join(LOCK_NAME)), 0o600);
        // The node's own user is let in as before.
        Client::greeted(&path).await;
        node.stop.send_replace(true);
        node.task.await.unwrap();

        // Taken again as it is. Without the group the same directory is refused: it is
        // no longer this user's alone.
        drop(Listener::bind(shared).unwrap());
        let e = Listener::bind(options(&path)).unwrap_err().to_string();
        assert!(e.contains("open to group or others"), "{e}");
        // So is one the group could write to.
        std::fs::set_permissions(&dir, Permissions::from_mode(0o730)).unwrap();
        let mut grouped = options(&path);
        grouped.group = Some(g);
        let e = Listener::bind(grouped).unwrap_err().to_string();
        assert!(e.contains("writable by its group"), "{e}");
    }

    #[tokio::test]
    async fn another_user_let_in_needs_a_group() {
        let dir = scratch("needs-group").join("ctl");
        let path = dir.join("control.sock");
        let own = rustix::process::geteuid().as_raw();
        let other = if own == 4242 { 4243 } else { 4242 };
        let mut o = options(&path);
        o.allow_uids = vec![0, other];
        let e = Listener::bind(o.clone()).unwrap_err().to_string();
        assert!(
            e.contains("name a group they are in with --control-group"),
            "{e}"
        );
        // Refused before anything is made.
        assert!(!dir.exists());

        // Root and the node's own user need none: root reaches any socket.
        o.allow_uids = vec![0, own];
        drop(Listener::bind(o.clone()).unwrap());
        assert_eq!(mode(&dir), 0o700);
        // Another user with a group: the private directory is opened to that group.
        o.allow_uids = vec![other];
        o.group = Some(rustix::process::getegid().as_raw());
        drop(Listener::bind(o).unwrap());
        assert_eq!(mode(&dir), 0o710);
    }

    #[tokio::test]
    async fn hello_comes_first_and_names_a_version_the_node_speaks() {
        let path = scratch("hello").join("ctl").join("control.sock");
        let node = start(Listener::bind(options(&path)).unwrap());
        let mut c = Client::connect(&path).await;
        assert_eq!(c.code(1, &Call::Status).await, ErrorCode::BadRequest);
        // Before hello, anything else is bad_request, by its id: an unknown method, or a
        // value that would be refused, all the same.
        let reply = c
            .raw(br#"{"id":9,"method":"wallet.balance"}"#)
            .await
            .unwrap();
        assert_eq!(reply.id, 9);
        assert_eq!(reply.error.unwrap().code, ErrorCode::BadRequest);
        let long = Call::Add(VideoRef { a: "x".repeat(600) });
        assert_eq!(c.code(10, &long).await, ErrorCode::BadRequest);

        let old = Call::Hello(proto::Hello {
            proto: 0,
            client: String::new(),
        });
        let reply = c.call(2, &old).await.unwrap();
        let e = reply.error.unwrap();
        assert_eq!(e.code, ErrorCode::UnsupportedVersion);
        assert_eq!(e.proto, Some(proto::PROTO));
        // A refused hello greets nobody.
        assert_eq!(c.code(3, &Call::Status).await, ErrorCode::BadRequest);
        // Nor does one whose client name holds a key: refused by its field, never echoed.
        let pasted = Call::Hello(proto::Hello {
            proto: proto::PROTO,
            client: format!("nsec1{}", "q".repeat(58)),
        });
        let reply = c.call(6, &pasted).await.unwrap();
        assert_eq!(
            reply.error,
            Some(ErrorBody::about(ErrorCode::Invalid, "client"))
        );
        assert_eq!(c.code(7, &Call::Status).await, ErrorCode::BadRequest);
        assert!(node.handler.calls.lock().unwrap().is_empty());

        assert!(c.call(4, &hello()).await.unwrap().error.is_none());
        assert!(c.call(5, &Call::Status).await.unwrap().error.is_none());
        node.stop.send_replace(true);
    }

    #[tokio::test]
    async fn a_frame_that_is_not_a_request_is_refused_and_the_next_is_served() {
        let path = scratch("frames").join("ctl").join("control.sock");
        let node = start(Listener::bind(options(&path)).unwrap());
        let mut c = Client::greeted(&path).await;

        // Not JSON, not an object, a member named twice, an unknown method, an unknown
        // field, a value too long.
        for (body, code) in [
            (b"hello".to_vec(), ErrorCode::BadRequest),
            (b"[1,2,3]".to_vec(), ErrorCode::BadRequest),
            (
                br#"{"id":4,"method":"status","method":"keys"}"#.to_vec(),
                ErrorCode::BadRequest,
            ),
            (
                br#"{"id":4,"method":"wallet.balance"}"#.to_vec(),
                ErrorCode::UnknownMethod,
            ),
            (
                br#"{"id":4,"method":"status","extra":1}"#.to_vec(),
                ErrorCode::BadRequest,
            ),
            (
                format!(
                    r#"{{"id":4,"method":"add","params":{{"a":"{}"}}}}"#,
                    "x".repeat(600)
                )
                .into_bytes(),
                ErrorCode::Invalid,
            ),
        ] {
            assert_eq!(c.raw(&body).await.unwrap().error.unwrap().code, code);
        }
        // An nsec in any field, a title here, is refused by its field and never repeated.
        let publish = Call::Publish(proto::Publish {
            attempt: "0".repeat(proto::ATTEMPT_HEX),
            package: "/p".to_owned(),
            key: format!("npub1{}", "q".repeat(58)),
            title: format!("my NSEC1{}", "q".repeat(58)),
            description: None,
            alt: None,
            tags: vec![],
        });
        let reply = c.call(4, &publish).await.unwrap();
        assert_eq!(
            reply.error,
            Some(ErrorBody::about(ErrorCode::Invalid, "title"))
        );
        // None of them reached the node, and the connection still works.
        assert!(node.handler.calls.lock().unwrap().is_empty());
        assert!(c.call(5, &Call::Status).await.unwrap().error.is_none());

        // A result too large for a frame is an error, not silence.
        assert_eq!(
            c.code(6, &Call::List(List::default())).await,
            ErrorCode::Internal
        );
        node.stop.send_replace(true);
    }

    #[tokio::test]
    async fn a_handler_that_fails_is_answered_internal_and_the_connection_goes_on() {
        let path = scratch("fails").join("ctl").join("control.sock");
        let node = start(Listener::bind(options(&path)).unwrap());
        let mut c = Client::greeted(&path).await;
        // It panicked.
        assert_eq!(c.code(2, &Call::Resume(video())).await, ErrorCode::Internal);
        // Its result is not an object.
        assert_eq!(c.code(3, &Call::Routes(video())).await, ErrorCode::Internal);
        assert!(c.call(4, &Call::Status).await.unwrap().error.is_none());
        node.stop.send_replace(true);
        node.task.await.unwrap();
    }

    #[tokio::test]
    async fn a_refusal_carries_its_code_s_own_words_and_a_field_only_by_name() {
        let path = scratch("refusal").join("ctl").join("control.sock");
        let node = start(Listener::bind(options(&path)).unwrap());
        let mut c = Client::greeted(&path).await;
        // The handler wrote the client's value into the text and into `field`, and added a
        // version: only the code goes out, in its own words.
        let pasted = Call::Sources(VideoRef {
            a: format!("{A}?{}", "7f".repeat(32)),
        });
        let reply = c.call(2, &pasted).await.unwrap();
        assert_eq!(reply.error, Some(ErrorBody::new(ErrorCode::NotFound)));
        // A value that looks like a name is still not one the protocol has.
        let bunny = Call::Sources(VideoRef {
            a: "bunny".to_owned(),
        });
        let reply = c.call(6, &bunny).await.unwrap();
        assert_eq!(reply.error, Some(ErrorBody::new(ErrorCode::NotFound)));
        // A field the protocol names goes out as it is.
        let lookup = Call::Lookup(Lookup {
            npub: format!("npub1{}", "q".repeat(58)),
            namespace: "nfx:testnet:1".to_owned(),
            cursor: None,
        });
        let reply = c.call(3, &lookup).await.unwrap();
        assert_eq!(
            reply.error,
            Some(ErrorBody::about(ErrorCode::Invalid, "npub"))
        );
        // A code no node sends, and a version only the server answers: the node failed.
        assert_eq!(c.code(4, &Call::SettingsGet).await, ErrorCode::Internal);
        let status = Call::PublishStatus(PublishStatus {
            attempt: "0".repeat(32),
        });
        let reply = c.call(5, &status).await.unwrap();
        assert_eq!(reply.error, Some(ErrorBody::new(ErrorCode::Internal)));
        node.stop.send_replace(true);
    }

    #[test]
    fn a_field_is_sent_only_when_the_protocol_names_it() {
        for name in [
            "a",
            "npub",
            "iroh_relays",
            "cap_bytes",
            "settings",
            "package",
        ] {
            let e = ErrorBody {
                field: Some(name.to_owned()),
                ..ErrorBody::new(ErrorCode::Invalid)
            };
            assert_eq!(refusal(e).field.as_deref(), Some(name));
        }
        for value in [
            "",
            "bunny",
            "npub1qqqq",
            "wss://relay.example.org",
            "/home/me/bunny.pkg",
            A,
            "Bunny",
            "wallet",
        ] {
            let e = ErrorBody {
                field: Some(value.to_owned()),
                ..ErrorBody::new(ErrorCode::Invalid)
            };
            assert_eq!(refusal(e), ErrorBody::new(ErrorCode::Invalid), "{value}");
        }
    }

    #[tokio::test]
    async fn a_node_removes_only_its_own_socket_when_its_directory_was_replaced() {
        let d = scratch("replaced");
        let path = d.join("ctl").join("control.sock");
        let first = Listener::bind(options(&path)).unwrap();
        // The directory is moved away, and a second node takes the path: a new directory,
        // with a lock of its own.
        std::fs::rename(d.join("ctl"), d.join("moved")).unwrap();
        let node = start(Listener::bind(options(&path)).unwrap());
        // The first goes, and removes its socket where it bound it, never the second's.
        drop(first);
        assert!(!d.join("moved").join("control.sock").exists());
        Client::greeted(&path).await;
        node.stop.send_replace(true);
        node.task.await.unwrap();
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn a_stop_wins_over_a_request_that_came_after_it() {
        let path = scratch("stop-first").join("ctl").join("control.sock");
        let listener = Listener::bind(options(&path)).unwrap();
        let node = start_with(listener, slow(Duration::from_millis(300)));
        let mut c = Client::greeted(&path).await;
        // A slow request, and another written right behind it.
        let mut both = proto::encode(&Request::new(2, &Call::Pause(video()))).unwrap();
        both.extend(proto::encode(&Request::new(3, &Call::Status)).unwrap());
        c.write(&both).await;
        eventually("the pause began", || {
            *node.handler.calls.lock().unwrap() == ["pause"]
        })
        .await;
        node.stop.send_replace(true);
        // The one begun is answered; the one waiting behind it is never begun.
        assert_eq!(c.reply().await.unwrap().id, 2);
        assert!(c.reply().await.is_none());
        node.task.await.unwrap();
        assert_eq!(*node.handler.calls.lock().unwrap(), ["pause"]);
    }

    #[tokio::test]
    async fn a_shutdown_is_carried_out_when_its_client_leaves_before_the_answer() {
        let path = scratch("quit-gone").join("ctl").join("control.sock");
        let mut allowed = options(&path);
        allowed.allow_shutdown = true;
        let mut node = start(Listener::bind(allowed).unwrap());
        let mut c = Client::greeted(&path).await;
        c.send(2, &Call::Shutdown).await;
        drop(c);
        timeout(Duration::from_secs(5), node.quit.wait_for(|quit| *quit))
            .await
            .expect("the node was never told to quit")
            .unwrap();
        node.stop.send_replace(true);
    }

    #[tokio::test]
    async fn a_frame_outside_the_limits_ends_the_connection() {
        let path = scratch("limits").join("ctl").join("control.sock");
        let node = start(Listener::bind(options(&path)).unwrap());

        // Too large, or empty: said once, with id 0, before any body is read, then closed.
        for header in [
            u32::try_from(proto::MAX_FRAME + 1).unwrap().to_be_bytes(),
            [0, 0, 0, 0],
        ] {
            let mut c = Client::greeted(&path).await;
            c.write(&header).await;
            let reply = c.reply().await.unwrap();
            assert_eq!(reply.id, 0);
            assert_eq!(reply.error.unwrap().code, ErrorCode::TooLarge);
            assert!(c.reply().await.is_none());
        }
        node.stop.send_replace(true);
    }

    #[tokio::test]
    async fn slow_idle_and_greedy_clients_are_cut_off() {
        let path = scratch("slow").join("ctl").join("control.sock");
        let limits = Limits {
            connections: 2,
            idle: Duration::from_millis(1500),
            frame: Duration::from_millis(300),
            per_sec: 5,
        };
        let node = start(Listener::bind(options(&path)).unwrap().with_limits(limits));

        // A frame that does not arrive whole in time.
        let mut c = Client::greeted(&path).await;
        c.write(&[0, 0, 0, 100, b'{']).await;
        assert!(c.reply().await.is_none());

        // A connection that asks nothing.
        let mut c = Client::greeted(&path).await;
        tokio::time::sleep(Duration::from_millis(2000)).await;
        assert!(c.reply().await.is_none());

        // More requests in a second than allowed: refused by id, and served again later.
        let mut c = Client::greeted(&path).await; // the first of the five
        for id in 2..=5 {
            assert!(c.call(id, &Call::Status).await.unwrap().error.is_none());
        }
        assert_eq!(c.code(6, &Call::Status).await, ErrorCode::RateLimited);
        assert_eq!(c.code(7, &Call::Status).await, ErrorCode::RateLimited);
        // The refused ones never reached the node.
        assert_eq!(node.handler.calls.lock().unwrap().len(), 4);
        // A second later (and still inside the idle limit) it is served again.
        tokio::time::sleep(Duration::from_millis(1050)).await;
        assert!(c.call(8, &Call::Status).await.unwrap().error.is_none());
        assert_eq!(node.handler.calls.lock().unwrap().len(), 5);
        node.stop.send_replace(true);
    }

    #[tokio::test]
    async fn a_frame_must_come_whole_within_the_limit_of_its_first_byte() {
        let path = scratch("first-byte").join("ctl").join("control.sock");
        let limits = Limits {
            frame: Duration::from_millis(500),
            idle: Duration::from_secs(3),
            ..Limits::default()
        };
        let node = start(Listener::bind(options(&path)).unwrap().with_limits(limits));
        let frame = proto::encode(&Request::new(2, &Call::Status)).unwrap();

        // The header's first byte, then the rest after the frame limit: the idle limit
        // does not stretch a frame that has begun. Closed, and never served.
        let mut c = Client::greeted(&path).await;
        c.write(&frame[..1]).await;
        tokio::time::sleep(Duration::from_millis(800)).await;
        let _ = c.0.write_all(&frame[1..]).await;
        assert!(c.reply().await.is_none());
        assert!(node.handler.calls.lock().unwrap().is_empty());

        // Within the limit, a frame that comes in pieces is served.
        let mut c = Client::greeted(&path).await;
        for piece in frame.chunks(10) {
            c.write(piece).await;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(c.reply().await.unwrap().error.is_none());
        assert_eq!(*node.handler.calls.lock().unwrap(), ["status"]);
        node.stop.send_replace(true);
    }

    #[test]
    fn the_rate_limit_holds_in_any_one_second() {
        let t0 = Instant::now();
        let at = |ms| t0 + Duration::from_millis(ms);
        let mut rate = Rate::new(3);
        assert!(rate.admit(at(0)));
        assert!(rate.admit(at(900)));
        assert!(rate.admit(at(900)));
        // A fourth inside the second: refused, and not counted.
        assert!(!rate.admit(at(950)));
        // At 1000 the first is a second old. A clock second starting there would let three
        // more in at once; the second from 900 still holds two.
        assert!(rate.admit(at(1000)));
        assert!(!rate.admit(at(1050)));
        assert!(!rate.admit(at(1899)));
        assert!(rate.admit(at(1900)));
        assert!(rate.admit(at(1900)));
        assert!(!rate.admit(at(1900)));
    }

    #[tokio::test]
    async fn the_idle_limit_does_not_run_while_a_request_is_answered() {
        let path = scratch("busy").join("ctl").join("control.sock");
        let limits = Limits {
            idle: Duration::from_millis(400),
            frame: Duration::from_millis(400),
            ..Limits::default()
        };
        let listener = Listener::bind(options(&path)).unwrap().with_limits(limits);
        let node = start_with(listener, slow(Duration::from_millis(1000)));
        let mut c = Client::greeted(&path).await;
        // Answered after more than twice the idle limit, and the connection is still open.
        let reply = c.call(2, &Call::Pause(video())).await.unwrap();
        assert_eq!((reply.id, reply.error), (2, None));
        assert!(c.call(3, &Call::Status).await.unwrap().error.is_none());
        // Once it is answered, the idle limit runs again.
        tokio::time::sleep(Duration::from_millis(800)).await;
        assert!(c.reply().await.is_none());
        node.stop.send_replace(true);
        node.task.await.unwrap();
    }

    #[tokio::test]
    async fn a_request_begun_is_finished_when_its_client_leaves() {
        let path = scratch("leaves").join("ctl").join("control.sock");
        let listener = Listener::bind(options(&path)).unwrap();
        let node = start_with(listener, slow(Duration::from_millis(300)));
        let mut c = Client::greeted(&path).await;
        c.send(2, &Call::Pause(video())).await;
        eventually("the pause began", || {
            *node.handler.calls.lock().unwrap() == ["pause"]
        })
        .await;
        drop(c);
        eventually("the pause finished", || {
            *node.handler.finished.lock().unwrap() == ["pause"]
        })
        .await;
        // Its slot comes back once the request is done: two more are let in.
        let _a = Client::let_in(&path).await;
        let _b = Client::let_in(&path).await;
        node.stop.send_replace(true);
        node.task.await.unwrap();
    }

    #[tokio::test]
    async fn a_request_begun_is_finished_before_the_server_stops() {
        let path = scratch("stops").join("ctl").join("control.sock");
        let listener = Listener::bind(options(&path)).unwrap();
        let node = start_with(listener, slow(Duration::from_millis(500)));
        let mut busy = Client::greeted(&path).await;
        let mut waiting = Client::greeted(&path).await;
        busy.send(2, &Call::Pause(video())).await;
        eventually("the pause began", || {
            *node.handler.calls.lock().unwrap() == ["pause"]
        })
        .await;

        node.stop.send_replace(true);
        // A connection waiting for its next request is closed at once.
        assert!(waiting.reply().await.is_none());
        // The busy one is answered, then closed.
        let reply = busy.reply().await.expect("the pause was answered");
        assert_eq!((reply.id, reply.error), (2, None));
        assert!(busy.reply().await.is_none());
        // The server ends only once the request has: it was never cut off.
        node.task.await.unwrap();
        assert_eq!(*node.handler.finished.lock().unwrap(), ["pause"]);
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn a_third_connection_is_closed_and_a_freed_slot_is_reused() {
        let path = scratch("slots").join("ctl").join("control.sock");
        let node = start(Listener::bind(options(&path)).unwrap());
        let first = Client::greeted(&path).await;
        let mut second = Client::greeted(&path).await;

        let mut third = Client::connect(&path).await;
        // It may be closed before or after the write; either way no reply comes.
        let _ = third
            .0
            .write_all(&proto::encode(&Request::new(1, &hello())).unwrap())
            .await;
        assert!(third.reply().await.is_none());

        // The two that were let in are still served.
        assert!(second.call(2, &Call::Status).await.unwrap().error.is_none());
        drop(first);
        // The slot comes back once the node has seen the first one close.
        let mut freed = None;
        for _ in 0..50 {
            let mut c = Client::connect(&path).await;
            let _ =
                c.0.write_all(&proto::encode(&Request::new(1, &hello())).unwrap())
                    .await;
            if let Some(reply) = c.reply().await {
                freed = Some(reply);
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(freed.expect("the slot was never freed").error.is_none());
        node.stop.send_replace(true);
    }

    #[tokio::test]
    async fn shutdown_is_the_operator_s_to_allow() {
        // Not allowed: denied, and the node is not told to quit.
        let path = scratch("quit-no").join("ctl").join("control.sock");
        let node = start(Listener::bind(options(&path)).unwrap());
        let mut c = Client::greeted(&path).await;
        assert_eq!(c.code(2, &Call::Shutdown).await, ErrorCode::Denied);
        assert!(!*node.quit.borrow());
        node.stop.send_replace(true);

        // Allowed: answered first, then the node is told, and the handler never sees it.
        let path = scratch("quit-yes").join("ctl").join("control.sock");
        let mut allowed = options(&path);
        allowed.allow_shutdown = true;
        let mut node = start(Listener::bind(allowed).unwrap());
        let mut c = Client::connect(&path).await;
        let ok: HelloOk = c.call(1, &hello()).await.unwrap().into_result().unwrap();
        assert_eq!(ok.caps, [cap::LIBRARY, cap::SHUTDOWN]);
        // Before hello it is refused like anything else.
        let mut early = Client::connect(&path).await;
        assert_eq!(early.code(1, &Call::Shutdown).await, ErrorCode::BadRequest);
        assert!(!*node.quit.borrow());

        let done: Done = c
            .call(2, &Call::Shutdown)
            .await
            .unwrap()
            .into_result()
            .unwrap();
        assert_eq!(done, Done {});
        timeout(Duration::from_secs(5), node.quit.wait_for(|quit| *quit))
            .await
            .expect("the node was never told to quit")
            .unwrap();
        assert!(node.handler.calls.lock().unwrap().is_empty());
        node.stop.send_replace(true);
    }

    #[test]
    fn an_answer_is_one_object_naming_each_member_once() {
        assert_eq!(answer(&Done {}), Ok(serde_json::json!({})));
        assert_eq!(answer(&5).unwrap_err().code, ErrorCode::Internal);
        assert_eq!(answer(&[1, 2]).unwrap_err().code, ErrorCode::Internal);

        struct Twice;
        impl Serialize for Twice {
            fn serialize<S: serde::Serializer>(
                &self,
                s: S,
            ) -> core::result::Result<S::Ok, S::Error> {
                use serde::ser::SerializeMap as _;
                let mut map = s.serialize_map(Some(2))?;
                map.serialize_entry("a", "one")?;
                map.serialize_entry("a", "two")?;
                map.end()
            }
        }
        assert_eq!(answer(&Twice).unwrap_err().code, ErrorCode::Internal);
    }

    #[test]
    fn a_log_line_carries_only_what_is_safe_to_print() {
        // A client's name only of the form `name/version`.
        for name in [
            "nutflix-manager/0.1.0",
            "test/1",
            "t",
            "nfx-tray/1.2.3-rc.1+b7",
        ] {
            assert_eq!(client_name(name), Some(name));
        }
        let hex = "ab".repeat(32);
        for name in [
            "",
            "a\nb",
            "x\x1b[31m",
            "\"quoted\"",
            "nutflix manager",
            "Nutflix-Manager/0.1.0",
            "1nutflix/0.1",
            "nutflix/",
            "/0.1",
            "a/b/c",
            "e\u{202e}",
            &"a".repeat(33),
            &format!("a/{}", "1".repeat(25)),
            // Nor does a key in hex split across the two.
            &format!("{}/{}", &hex[..32], &hex[32..]),
            &format!("{}/{}", &hex[..40], &hex[40..]),
        ] {
            assert_eq!(client_name(name), None, "{name:?}");
        }

        // A video's address, without its creator: checked only to be 64 hex digits, it
        // may be a secret key in hex as well as a public one.
        assert_eq!(subject(&Call::Pause(video())), format!(" {LOGGED}"));
        assert_eq!(
            subject(&Call::Remove(Remove {
                a: A.to_owned(),
                delete_files: true,
            })),
            format!(" {LOGGED} and its files")
        );
        let secret = "7f".repeat(32);
        let pasted = A.replace(&"ab".repeat(32), &secret);
        let about = subject(&Call::Add(VideoRef { a: pasted.clone() }));
        assert_eq!(about, format!(" {LOGGED}"));
        assert!(!about.contains(&secret));
        // What is not an address is not logged at all: a line of its own, or a secret key
        // pasted into the address field, in hex as a key file holds it or as an nsec.
        let hex = "7f".repeat(32);
        let nsec = format!("nsec1{}", "q".repeat(58));
        for a in [format!("{A}\ncontrol: shutdown: ok"), hex, nsec] {
            assert_eq!(subject(&Call::Add(VideoRef { a: a.clone() })), "");
            let r = Remove {
                a,
                delete_files: true,
            };
            assert_eq!(subject(&Call::Remove(r)), " and its files");
        }
        let set = Call::SettingsSet(SettingsSet {
            settings: SettingsPatch {
                relays: Some(vec!["wss://relay.example.org".to_owned()]),
                seeding: Some(false),
                ..SettingsPatch::default()
            },
        });
        // The names of the settings, never their values.
        assert_eq!(subject(&set), " relays,seeding");
        assert_eq!(subject(&Call::KeyCreate), "");

        // A publish names the address it made, checked the same way; nothing else a
        // result carries is logged, a key least of all.
        let made = |answer| made(&reply_to(1, "publish", answer));
        let published = Ok(serde_json::json!({"a": A, "relays": 3}));
        assert_eq!(made(published), format!(" {LOGGED}"));
        // Nor is the creator of the address a result names.
        let named = made(Ok(serde_json::json!({"a": pasted, "relays": 3})));
        assert_eq!(named, format!(" {LOGGED}"));
        let odd = Ok(serde_json::json!({"a": format!("{A}\nx"), "relays": 3}));
        assert_eq!(made(odd), "");
        let key = Ok(serde_json::json!({"npub": "npub1qqqq"}));
        assert_eq!(made(key), "");
        assert_eq!(made(Ok(serde_json::json!({"a": 5}))), "");
        assert_eq!(made(Err(ErrorBody::new(ErrorCode::Invalid))), "");

        // An address that is one, and holds a key: a video id that is a whole nsec, or a
        // network that begins one. Not logged, whether the client sent it or a result named
        // it; the line keeps the method and the outcome.
        let creator = "ab".repeat(32);
        let nsec = format!("nsec1{}", "q".repeat(58));
        for a in [
            format!("38504:{creator}:nfx:testnet:1:{nsec}"),
            format!(
                "38504:{creator}:nfx:nsec1{}:1:big-buck-bunny",
                "q".repeat(27)
            ),
        ] {
            assert!(nfx_proto::beacon::parse_a_tag(&a).is_ok(), "{a}");
            let about = subject(&Call::Add(VideoRef { a: a.clone() }));
            assert_eq!(about, "");
            let refused = reply_to(1, "add", Err(ErrorBody::new(ErrorCode::Invalid)));
            assert_eq!(
                change_line("add", about, &refused),
                format!("control: add: {}", ErrorCode::Invalid.text())
            );
            assert_eq!(made(Ok(serde_json::json!({"a": a, "relays": 3}))), "");
        }
    }

    #[test]
    fn a_change_is_logged_as_the_client_is_told_it() {
        let line = |about: &str, answer| {
            change_line("pause", about.to_owned(), &reply_to(9, "pause", answer))
        };
        let about = format!(" {LOGGED}");
        assert_eq!(
            line(&about, Ok(serde_json::json!({}))),
            format!("control: pause {LOGGED}: ok")
        );
        assert_eq!(
            line(&about, Err(ErrorBody::new(ErrorCode::OverCap))),
            format!("control: pause {LOGGED}: over the storage cap")
        );
        // Told `internal`, and logged so: a result that is not an object, a refusal only the
        // server may give, and a result too large for a frame.
        let failed = format!("control: pause {LOGGED}: the node failed");
        assert_eq!(line(&about, Ok(serde_json::Value::from(5))), failed);
        assert_eq!(
            line(&about, Err(ErrorBody::new(ErrorCode::Unknown))),
            failed
        );
        let version = ErrorBody {
            proto: Some(proto::PROTO),
            ..ErrorBody::new(ErrorCode::UnsupportedVersion)
        };
        assert_eq!(line(&about, Err(version)), failed);
        let huge = serde_json::json!({ "x": "y".repeat(proto::MAX_FRAME) });
        assert_eq!(line(&about, Ok(huge)), failed);
        // A publish names what it made only when it is told so.
        let published = || Ok(serde_json::json!({"a": A, "relays": 3}));
        assert_eq!(
            change_line(
                "publish",
                String::new(),
                &reply_to(9, "publish", published())
            ),
            format!("control: publish {LOGGED}: ok")
        );
        assert_eq!(
            change_line(
                "publish",
                String::new(),
                &reply_to(9, "publish", Err(ErrorBody::new(ErrorCode::Unavailable)))
            ),
            "control: publish: not available now"
        );
    }

    #[tokio::test]
    async fn a_hello_too_large_to_send_greets_nobody() {
        let path = scratch("huge-hello").join("ctl").join("control.sock");
        let fake = Fake {
            huge_hello: true,
            ..Fake::default()
        };
        let node = start_with(Listener::bind(options(&path)).unwrap(), fake);
        let mut c = Client::connect(&path).await;
        assert_eq!(c.code(1, &hello()).await, ErrorCode::Internal);
        // Told the node failed, the client is not greeted: the next request is refused
        // as one before `hello`, and never reaches the node.
        assert_eq!(c.code(2, &Call::Status).await, ErrorCode::BadRequest);
        assert!(node.handler.calls.lock().unwrap().is_empty());
        node.stop.send_replace(true);
        node.task.await.unwrap();
    }

    #[tokio::test]
    async fn a_second_node_refused_leaves_the_directory_as_it_was() {
        let dir = scratch("second").join("ctl");
        let path = dir.join("control.sock");
        let g = rustix::process::getegid().as_raw();
        let first = Listener::bind(options(&path)).unwrap();
        assert_eq!((mode(&dir), gid(&dir)), (0o700, g));
        // A second start that would open the directory to a group: refused by the lock,
        // before it changed anything.
        let mut grouped = options(&path);
        grouped.group = Some(g);
        let e = Listener::bind(grouped.clone()).unwrap_err().to_string();
        assert!(e.contains("another node holds this control socket"), "{e}");
        assert_eq!((mode(&dir), gid(&dir)), (0o700, g));
        // The first starts again as it was.
        drop(first);
        drop(Listener::bind(options(&path)).unwrap());
        // Once it has the lock, the second opens the directory to its group.
        drop(Listener::bind(grouped).unwrap());
        assert_eq!((mode(&dir), gid(&dir)), (0o710, g));
    }

    #[tokio::test]
    async fn a_grouped_start_refused_at_the_socket_s_name_leaves_the_directory_as_it_was() {
        let dir = scratch("refused-grant").join("ctl");
        crate::private::dir(&dir, "test directory", None).unwrap();
        let before = (mode(&dir), gid(&dir));
        assert_eq!(before.0, 0o700);
        // Something that is not a socket at the name: refused before the group is given
        // anything.
        let path = dir.join("control.sock");
        std::fs::write(&path, b"mine").unwrap();
        let mut grouped = options(&path);
        grouped.group = Some(rustix::process::getegid().as_raw());
        let e = Listener::bind(grouped).unwrap_err().to_string();
        assert!(e.contains("is not a socket"), "{e}");
        assert_eq!((mode(&dir), gid(&dir)), before);
        // So a start without the group, by another name, takes the directory as it was.
        drop(Listener::bind(options(&dir.join("other.sock"))).unwrap());
        assert_eq!((mode(&dir), gid(&dir)), before);
    }

    /// A directory its owner may not write to (0500): the bind fails there. Given to the
    /// group first, it would have been made 0710, and the bind would have gone through. Root
    /// may write to any directory, so as root this test runs itself again as another user.
    #[tokio::test]
    async fn a_grouped_start_whose_bind_fails_leaves_the_directory_as_it_was() {
        const NAME: &str = concat!(
            "control::server::tests::",
            "a_grouped_start_whose_bind_fails_leaves_the_directory_as_it_was",
        );
        if rustix::process::geteuid().is_root() {
            use crate::private::tests::{rerun_as_test_user, test_user_dir};
            if let Some(tmp) = test_user_dir("bind-fails") {
                rerun_as_test_user(NAME, &tmp, &[]);
            }
            return;
        }
        let dir = scratch("bind-fails").join("ctl");
        let path = dir.join("control.sock");
        // A lock file from an earlier start, so this one opens it rather than makes it.
        drop(Listener::bind(options(&path)).unwrap());
        std::fs::set_permissions(&dir, Permissions::from_mode(0o500)).unwrap();
        // Another of this user's groups where it has one, so that a move would show too.
        let egid = rustix::process::getegid().as_raw();
        let target = rustix::process::getgroups()
            .unwrap()
            .into_iter()
            .map(|g| g.as_raw())
            .find(|g| *g != egid)
            .unwrap_or(egid);
        let before = (mode(&dir), gid(&dir));
        assert_eq!(before, (0o500, egid));
        let mut grouped = options(&path);
        grouped.group = Some(target);
        let e = Listener::bind(grouped.clone()).unwrap_err().to_string();
        // Refused at the bind, with the directory as it was and no socket left.
        assert_eq!((mode(&dir), gid(&dir)), before, "{e}");
        assert!(std::fs::symlink_metadata(&path).is_err());
        // Writable again, the same start binds, and gives the directory to the group.
        std::fs::set_permissions(&dir, Permissions::from_mode(0o700)).unwrap();
        drop(Listener::bind(grouped).unwrap());
        assert_eq!((mode(&dir), gid(&dir)), (0o710, target));
    }

    #[test]
    fn a_replayed_publish_refusal_says_no_more_than_the_refusal_did() {
        use serde_json::json;
        let status = |result| reply_to(1, "publish.status", Ok(result));
        // Running, and what a publish made: as the handler wrote them.
        for kept in [
            json!({"running": true}),
            json!({"running": false, "a": A, "relays": 3}),
        ] {
            assert_eq!(status(kept.clone()).result, Some(kept));
        }
        // A refusal: its code, and its field only by a name the protocol has, as a refusal
        // sent directly ([`refusal`]).
        let refused = |result| status(result).result.expect("a status");
        let package = json!({"running": false, "error": "invalid", "field": "package"});
        assert_eq!(refused(package.clone()), package);
        for field in ["/home/me/bunny.pkg", "bunny", A] {
            assert_eq!(
                refused(json!({"running": false, "error": "invalid", "field": field})),
                json!({"running": false, "error": "invalid"}),
                "{field}"
            );
        }
        // Whatever else a handler put in it is dropped; a code only the server gives, or one
        // no node sends, is `internal`.
        assert_eq!(
            refused(json!({"running": false, "error": "not_found", "why": "/home/me/bunny.pkg"})),
            json!({"running": false, "error": "not_found"})
        );
        for code in ["unsupported_version", "unknown", "wallet_locked"] {
            assert_eq!(
                refused(json!({"running": false, "error": code})),
                json!({"running": false, "error": "internal"}),
                "{code}"
            );
        }
        // A refusal, or a status with no refusal, in none of the three forms: the node
        // failed. Never sent as the handler wrote it, which a client would refuse.
        for bad in [
            json!({"running": false, "error": 5}),
            json!({"running": true, "error": "invalid"}),
            json!({"running": false, "a": A, "relays": 3, "error": "invalid"}),
            json!({"running": false}),
            json!({}),
            json!({"running": true, "a": A}),
            json!({"running": false, "a": A}),
            json!({"running": false, "relays": 3}),
            json!({"running": false, "a": A, "relays": 3, "field": "package"}),
            json!({"running": "no"}),
        ] {
            assert_eq!(
                status(bad.clone()).error,
                Some(ErrorBody::new(ErrorCode::Internal)),
                "{bad}"
            );
        }
    }

    /// The umask is the whole process's, and the tests beside this one make files and check
    /// their modes: it is changed only in a child that runs this test alone.
    #[test]
    fn a_lock_made_under_umask_0200_opens_again() {
        const NAME: &str = "control::server::tests::a_lock_made_under_umask_0200_opens_again";
        const ALONE: &str = "NUTFLIXD_TEST_ALONE";
        if std::env::var_os(ALONE).is_none_or(|t| t != NAME) {
            // Root opens a lock whatever its mode: run as a user too, for the modes it
            // does not open.
            if rustix::process::geteuid().is_root() {
                use crate::private::tests::{rerun_as_test_user, test_user_dir};
                if let Some(tmp) = test_user_dir("lock-modes") {
                    rerun_as_test_user(NAME, &tmp, &[(ALONE, std::ffi::OsStr::new(NAME))]);
                }
            }
            let run = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--test-threads=1"])
                .env(ALONE, NAME)
                .output()
                .unwrap();
            let (out, err) = (
                String::from_utf8_lossy(&run.stdout),
                String::from_utf8_lossy(&run.stderr),
            );
            // Passed, and ran: a name that matched no test would pass too.
            assert!(
                run.status.success() && out.contains(" 1 passed"),
                "{out}\n{err}"
            );
            return;
        }
        // An existing private directory, then the owner's own write taken away: the lock is
        // made 0400.
        let dir = scratch("umask").join("ctl");
        crate::private::dir(&dir, "test directory", None).unwrap();
        rustix::process::umask(Mode::from_raw_mode(0o200));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _in = runtime.enter();
        let path = dir.join("control.sock");
        drop(Listener::bind(options(&path)).unwrap());
        assert_eq!(mode(&dir.join(LOCK_NAME)), 0o600);
        // So the next start opens it again.
        drop(Listener::bind(options(&path)).unwrap());
        // A start killed before it set the mode left the lock 0400 or 0200: the next start
        // opens it all the same, and sets it right.
        for left in [0o400, 0o200] {
            std::fs::set_permissions(dir.join(LOCK_NAME), Permissions::from_mode(left)).unwrap();
            drop(Listener::bind(options(&path)).unwrap());
            assert_eq!(mode(&dir.join(LOCK_NAME)), 0o600, "{left:o}");
        }
        // One left with no access at all is refused, saying how to set it right; never
        // as root, who opens it whatever its mode.
        if !rustix::process::geteuid().is_root() {
            std::fs::set_permissions(dir.join(LOCK_NAME), Permissions::from_mode(0o000)).unwrap();
            let e = Listener::bind(options(&path)).unwrap_err().to_string();
            assert!(e.contains("chmod 600"), "{e}");
        }
        // Anything that is not a regular file is no lock: a FIFO opens at once, and is
        // refused.
        std::fs::remove_file(dir.join(LOCK_NAME)).unwrap();
        rustix::fs::mknodat(
            rustix::fs::CWD,
            dir.join(LOCK_NAME),
            FileType::Fifo,
            Mode::from_raw_mode(0o600),
            0,
        )
        .unwrap();
        let e = Listener::bind(options(&path)).unwrap_err().to_string();
        assert!(e.contains("not a regular file"), "{e}");
    }

    #[tokio::test]
    async fn a_read_that_ends_past_its_deadline_is_not_taken() {
        let (mut client, mut node) = UnixStream::pair().unwrap();
        let frame = proto::encode(&Request::new(2, &Call::Status)).unwrap();
        client.write_all(&frame).await.unwrap();
        // Read from once, the node's end is known to be readable: the next read takes what
        // is there at its first look, before its timeout reads the clock.
        let mut header = [0u8; 4];
        node.read_exact(&mut header[..1]).await.unwrap();
        let past = tokio::time::Instant::now() - Duration::from_millis(1);
        assert!(!read_by(&mut node, &mut header[1..], past).await);
        // The rest of the header was read all the same: the clock refused it, not the
        // timeout.
        assert_eq!(header, frame[..4]);
        // Within its time, the same read is taken.
        let mut body = vec![0u8; frame.len() - 4];
        let by = tokio::time::Instant::now() + Duration::from_secs(5);
        assert!(read_by(&mut node, &mut body, by).await);
        assert_eq!(body, frame[4..]);
    }

    #[tokio::test]
    async fn a_hello_that_fails_is_answered_internal_and_greets_nobody() {
        let path = scratch("failing-hello").join("ctl").join("control.sock");
        let fake = Fake {
            failing_hello: true,
            ..Fake::default()
        };
        let node = start_with(Listener::bind(options(&path)).unwrap(), fake);
        let mut c = Client::connect(&path).await;
        assert_eq!(c.code(1, &hello()).await, ErrorCode::Internal);
        // Answered, not dropped; and not greeted: the next request is refused as one
        // before `hello`, and never reaches the node.
        assert_eq!(c.code(2, &Call::Status).await, ErrorCode::BadRequest);
        assert!(node.handler.calls.lock().unwrap().is_empty());
        node.stop.send_replace(true);
        node.task.await.unwrap();
    }

    #[tokio::test]
    async fn a_hello_again_that_fails_ungreets_the_connection() {
        for failing in [Failing::Panics, Failing::TooLarge] {
            let path = scratch("hello-again").join("ctl").join("control.sock");
            let fake = Fake {
                failing_again: Some(failing),
                ..Fake::default()
            };
            let node = start_with(Listener::bind(options(&path)).unwrap(), fake);
            let mut c = Client::greeted(&path).await;
            assert!(c.call(2, &Call::Status).await.unwrap().error.is_none());
            // Told the node failed, the connection is greeted no more: what follows is
            // refused as before a `hello`, and never reaches the node.
            assert_eq!(
                c.code(3, &hello()).await,
                ErrorCode::Internal,
                "{failing:?}"
            );
            assert_eq!(c.code(4, &Call::Status).await, ErrorCode::BadRequest);
            assert_eq!(node.handler.calls.lock().unwrap().len(), 1);
            node.stop.send_replace(true);
            node.task.await.unwrap();
        }
    }

    #[tokio::test]
    async fn each_connection_has_a_number_of_its_own() {
        let path = scratch("conns").join("ctl").join("control.sock");
        let node = start(Listener::bind(options(&path)).unwrap());
        for _ in 0..3 {
            let mut c = Client::greeted(&path).await;
            for id in 2..4 {
                assert!(c.call(id, &Call::Status).await.unwrap().error.is_none());
            }
        }
        let conns = node.handler.conns.lock().unwrap().clone();
        assert_eq!(conns.len(), 6);
        // The same on one connection, and never the same on two.
        for pair in conns.chunks(2) {
            assert_eq!(pair[0], pair[1]);
        }
        let mut each: Vec<u64> = conns.iter().step_by(2).copied().collect();
        each.dedup();
        assert_eq!(each.len(), 3, "{conns:?}");
        node.stop.send_replace(true);
        node.task.await.unwrap();
    }

    #[tokio::test]
    async fn the_socket_is_made_in_the_directory_held() {
        let d = scratch("held");
        let path = d.join("ctl");
        let held = crate::private::dir(&path, "test directory", None).unwrap();
        // The directory checked is moved away and another takes its path.
        std::fs::rename(&path, d.join("moved")).unwrap();
        crate::private::dir(&path, "test directory", None).unwrap();
        let at = held_path(&held, OsStr::new("control.sock")).unwrap();
        let _bound = UnixListener::bind(&at).unwrap();
        let made = std::fs::symlink_metadata(d.join("moved").join("control.sock")).unwrap();
        assert!(made.file_type().is_socket());
        assert!(std::fs::symlink_metadata(path.join("control.sock")).is_err());
    }

    #[tokio::test]
    async fn a_socket_something_still_listens_on_is_never_removed() {
        use std::os::unix::net::{UnixDatagram, UnixListener as Plain, UnixStream as PlainStream};
        let dir = scratch("live").join("ctl");
        let path = dir.join("control.sock");
        crate::private::dir(&dir, "test directory", None).unwrap();
        // A listener that takes no lock, and a datagram socket: both still bound.
        let live = Plain::bind(&path).unwrap();
        let e = Listener::bind(options(&path)).unwrap_err().to_string();
        assert!(e.contains("may still be in use"), "{e}");
        // It keeps its name, and still answers there.
        PlainStream::connect(&path).unwrap();
        drop(live);
        std::fs::remove_file(&path).unwrap();
        let live = UnixDatagram::bind(&path).unwrap();
        let e = Listener::bind(options(&path)).unwrap_err().to_string();
        assert!(e.contains("may still be in use"), "{e}");
        assert!(path.exists());
        // Once nothing is bound to it, it is a dead node's, and replaced.
        drop(live);
        let node = start(Listener::bind(options(&path)).unwrap());
        Client::greeted(&path).await;
        node.stop.send_replace(true);
        node.task.await.unwrap();
    }
}
