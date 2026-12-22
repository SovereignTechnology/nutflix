//! The headless NFX node (ADR 0008): one process that seeds videos over iroh, fetches
//! videos it is told to watch, serves an NFX-05 §6 origin with swarm pull-through, and
//! can embed an NFX-04 scoped relay (§7). Everything here is wiring; the protocol lives
//! in `nfx-node` and `nfx-proto`, but for [`stun`], a minimal STUN Binding responder, which
//! [`stun_server`] also runs on its own (`nutflixd stun`), announced over Nostr if asked.

/// A status line on stderr. Unlike `eprintln!` it never panics: a journal or pipe that has
/// gone away must not end a seeding node.
#[macro_export]
macro_rules! status {
    ($($arg:tt)*) => {{
        use ::std::io::Write as _;
        let _ = ::std::writeln!(::std::io::stderr(), $($arg)*);
    }};
}

pub mod control;
pub mod daemon;
pub mod keep;
pub mod key;
pub mod library;
pub mod package;
pub mod private;
pub mod publish;
pub mod shared;
pub mod stun;
pub mod stun_server;
mod web_swarms;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Node(#[from] nfx_node::NodeError),
    #[error("nfx: {0}")]
    Nfx(#[from] nfx_proto::Error),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Config(String),
}

pub type Result<T> = core::result::Result<T, Error>;
