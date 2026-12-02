//! Text that came from the node, a relay or a peer, made fit to show.
//!
//! A title is written by whoever published the video, and a node attached over SSH may be
//! someone else's machine: every string from the socket is hostile. egui draws plain text
//! only (no markup, no links), so what is left is text that pretends to be something else.
//! [`line`] drops control characters, bidirectional overrides and characters that take no
//! space, folds white space, and caps the length.

/// At most this many characters of a title.
pub const TITLE: usize = 120;
/// At most this many characters of a detail line, or of an error the node sent.
pub const DETAIL: usize = 200;
/// At most this many characters of an address shown in full.
pub const ADDRESS: usize = 160;

/// `s` as one line of plain text: no control, bidi or invisible characters, each run of
/// white space one space, no space at either end, and at most `max` characters, the last
/// of a cut line being `…`. It stops reading once it has more than `max`.
pub fn line(s: &str, max: usize) -> String {
    let mut kept: Vec<char> = Vec::with_capacity(max.min(s.len()) + 1);
    let mut gap = false;
    for c in s.chars() {
        if kept.len() > max {
            break;
        }
        if c.is_whitespace() {
            gap = !kept.is_empty();
        } else if c.is_control() || invisible(c) {
            // Dropped where it stands: "ab\u{202e}cd" reads "abcd".
        } else {
            if gap {
                kept.push(' ');
                gap = false;
            }
            kept.push(c);
        }
    }
    if kept.len() > max {
        kept.truncate(max.saturating_sub(1));
        while kept.last() == Some(&' ') {
            kept.pop();
        }
        if max > 0 {
            kept.push('…');
        }
    }
    kept.into_iter().collect()
}

/// A title as shown: [`line`] at [`TITLE`], or a placeholder when nothing is left.
pub fn title(s: &str) -> String {
    let t = line(s, TITLE);
    if t.is_empty() { "(no title)".into() } else { t }
}

/// The first `n` characters of an identifier (a node id, a peer id), if it is ASCII letters
/// and digits only; otherwise `?`.
pub fn short(id: &str, n: usize) -> String {
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return "?".into();
    }
    id.chars().take(n).collect()
}

/// A byte count for people: `0 B`, `512 B`, `1.5 KiB`, `12.0 GiB`.
pub fn bytes(n: u64) -> String {
    const UNITS: [&str; 6] = ["KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
    if n < 1024 {
        return format!("{n} B");
    }
    let mut v = n as f64 / 1024.0;
    let mut unit = 0;
    while v >= 1024.0 && unit + 1 < UNITS.len() {
        v /= 1024.0;
        unit += 1;
    }
    format!("{v:.1} {}", UNITS[unit])
}

/// Characters that draw nothing, or change how the text around them is drawn: the
/// bidirectional controls, joiners and spaces of no width, fillers that look blank, and
/// tag characters.
fn invisible(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{034F}'
            | '\u{061C}'
            | '\u{115F}'
            | '\u{1160}'
            | '\u{17B4}'
            | '\u{17B5}'
            | '\u{180B}'..='\u{180F}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{3164}'
            | '\u{FE00}'..='\u{FE0F}'
            | '\u{FEFF}'
            | '\u{FFA0}'
            | '\u{FFF0}'..='\u{FFFB}'
            | '\u{1BCA0}'..='\u{1BCA3}'
            | '\u{1D173}'..='\u{1D17A}'
            | '\u{E0000}'..='\u{E0FFF}'
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_loses_what_would_disguise_it() {
        // A right-to-left override would show "exe.gpj" as "jpg.exe".
        assert_eq!(line("cat\u{202e}gpj.exe", 50), "catgpj.exe");
        assert_eq!(line("a\u{2066}b\u{2069}c\u{200f}d", 50), "abcd");
        assert_eq!(line("in\u{200b}vis\u{feff}ible\u{2060}", 50), "invisible");
        assert_eq!(line("tag\u{e0041}\u{e007f}s", 50), "tags");
        assert_eq!(line("bell\u{7}\u{1b}[31mred\u{9b}", 50), "bell[31mred");
        assert_eq!(line("  two\n\nlines\t here  ", 50), "two lines here");
        assert_eq!(line("\u{2028}\u{3000}wide\u{a0}space", 50), "wide space");
        assert_eq!(line("\u{3164}\u{115f}", 50), "");
    }

    #[test]
    fn a_long_line_is_cut_and_says_so() {
        assert_eq!(line("abcdef", 6), "abcdef");
        assert_eq!(line("abcdefg", 6), "abcde…");
        assert_eq!(line("abcd efgh", 6), "abcd…");
        assert_eq!(line("anything", 0), "");
        // It counts characters, not bytes.
        assert_eq!(line(&"é".repeat(10), 4), "ééé…");
        // And reads no further than it needs to.
        let huge = "x".repeat(1 << 20);
        assert_eq!(line(&huge, TITLE).chars().count(), TITLE);
    }

    #[test]
    fn a_title_is_never_blank() {
        assert_eq!(title(" \u{200b} "), "(no title)");
        assert_eq!(title("Salt Flats"), "Salt Flats");
    }

    #[test]
    fn identifiers_and_sizes() {
        assert_eq!(short("ab12cd34ef", 6), "ab12cd");
        assert_eq!(short("ab12\u{202e}cd", 6), "?");
        assert_eq!(short("", 6), "?");
        assert_eq!(bytes(0), "0 B");
        assert_eq!(bytes(1023), "1023 B");
        assert_eq!(bytes(1536), "1.5 KiB");
        assert_eq!(bytes(12 << 30), "12.0 GiB");
        assert_eq!(bytes(u64::MAX), "16.0 EiB");
    }
}
