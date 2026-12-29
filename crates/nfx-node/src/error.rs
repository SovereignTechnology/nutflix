#[derive(Debug, thiserror::Error)]
pub enum NodeError {
    /// An NFX object failed verification (hash list, file, envelope).
    #[error("nfx: {0}")]
    Nfx(#[from] nfx_proto::Error),
    /// A peer served bytes whose sha256 is not the one the hash list names. Discard the
    /// peer for this session (NFX-05 §4).
    #[error("poisoned: {what}: expected sha256 {expected}, got {got}")]
    Poisoned {
        what: String,
        expected: String,
        got: String,
    },
    /// The video itself breaks NFX-05: its hash list does, or a file with the very bytes the list
    /// names. Every source has the same bytes, so asking another, or later, is no use.
    #[error("refused: {0}")]
    Refused(String),
    /// A collection's shape does not match the hash list (count or order).
    #[error("collection mismatch: {0}")]
    Collection(String),
    #[error("transport: {0}")]
    Transport(String),
    /// A Nostr relay operation failed (connect, publish, fetch).
    #[error("relay: {0}")]
    Relay(String),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

impl NodeError {
    pub(crate) fn transport(e: impl std::fmt::Display) -> Self {
        Self::Transport(e.to_string())
    }

    /// What is wrong with bytes that are the ones the manifest or its hash list names.
    pub(crate) fn refused(e: impl std::fmt::Display) -> Self {
        Self::Refused(e.to_string())
    }

    pub(crate) fn relay(e: impl std::fmt::Display) -> Self {
        Self::Relay(e.to_string())
    }
}

pub type Result<T> = core::result::Result<T, NodeError>;
