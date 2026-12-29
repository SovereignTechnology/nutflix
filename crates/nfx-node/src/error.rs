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

    /// What is wrong with bytes that are the ones the manifest or its hash list names. The text
    /// may quote them, and their creator chose them: it is kept to one line of 200 characters,
    /// with a space for each that `Debug` would not print, such as one that turns the line round.
    pub(crate) fn refused(e: impl std::fmt::Display) -> Self {
        let plain = |c: char| c.escape_debug().len() == 1 || matches!(c, '\'' | '"' | '\\');
        let shown = |c: char| if plain(c) { c } else { ' ' };
        Self::Refused(e.to_string().chars().take(200).map(shown).collect())
    }

    pub(crate) fn relay(e: impl std::fmt::Display) -> Self {
        Self::Relay(e.to_string())
    }
}

pub type Result<T> = core::result::Result<T, NodeError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refusal_is_one_short_line_whatever_it_quotes() {
        let odd = "a\nb\u{2028}c\u{202e}d\u{200b}'\"\\é";
        let quoted = format!("unknown variant `{odd}{}`", "x".repeat(1_000_000));
        let text = NodeError::refused(quoted).to_string();
        assert!(
            text.starts_with("refused: unknown variant `a b c d '\"\\éxxx"),
            "{text}"
        );
        assert!(text.chars().count() < 220, "{} characters", text.len());
    }
}
