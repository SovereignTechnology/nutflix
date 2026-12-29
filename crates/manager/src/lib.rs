//! The Nutflix manager: a window onto a `nutflixd`, over the node's private control socket
//! (ADR 0113, `docs/nfx/control.md`). It holds no keys, opens no network socket and links no
//! node code; the protocol's types are the node's own file, included below.

#[path = "../../nutflixd/src/control/proto.rs"]
pub mod proto;

pub mod app;
pub mod fake;
pub mod harden;
pub mod lookup;
pub mod node;
pub mod npub;
pub mod publish;
pub mod sandbox;
pub mod screens;
pub mod socket;
pub mod state;
pub mod text;
pub mod theme;
pub mod tray;
pub mod worker;
