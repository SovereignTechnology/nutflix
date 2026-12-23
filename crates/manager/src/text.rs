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

/// `s`, clean already, short enough for a line: its first `head` characters, `…`, and its last
/// `tail`. A key or an address is told apart by its two ends.
pub fn ends(s: &str, head: usize, tail: usize) -> String {
    let n = s.chars().count();
    if n <= head + tail + 1 {
        return s.to_owned();
    }
    let first: String = s.chars().take(head).collect();
    let last: String = s.chars().skip(n - tail).collect();
    format!("{first}…{last}")
}

/// `n` of something, for people: `1 relay`, `3 relays`.
pub fn count(n: usize, one: &str) -> String {
    format!("{n} {one}{}", if n == 1 { "" } else { "s" })
}

/// The day (UTC) a Unix time falls on, as `2026-12-23`. `None` for 0, which is what a node
/// sends when it does not know, and for a time past the year 9999.
pub fn day(unix: u64) -> Option<String> {
    /// The first second of the year 10000.
    const END: u64 = 253_402_300_800;
    if unix == 0 || unix >= END {
        return None;
    }
    // Counted in years that begin on 1 March, so a leap day is the last day of one: days
    // since 0000-03-01, then the 400-year era, the year of it, and the day of that year.
    let days = unix / 86_400 + 719_468;
    let (era, of_era) = (days / 146_097, days % 146_097);
    let year = (of_era - of_era / 1_460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year + year / 4 - year / 100);
    let from_march = (5 * of_year + 2) / 153;
    let day = of_year - (153 * from_march + 2) / 5 + 1;
    let month = if from_march < 10 {
        from_march + 3
    } else {
        from_march - 9
    };
    let year = year + era * 400 + u64::from(month <= 2);
    Some(format!("{year:04}-{month:02}-{day:02}"))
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

    #[test]
    fn a_long_key_shows_its_two_ends() {
        assert_eq!(ends("npub1abcdefghij", 6, 3), "npub1a…hij");
        assert_eq!(ends("short", 3, 2), "short");
        assert_eq!(ends("", 3, 2), "");
        assert_eq!(
            (count(1, "relay"), count(3, "relay"), count(0, "relay")),
            ("1 relay".into(), "3 relays".into(), "0 relays".into())
        );
    }

    #[test]
    fn a_time_is_shown_as_its_day_and_an_absurd_one_not_at_all() {
        for (unix, shown) in [
            (1, "1970-01-01"),
            (86_399, "1970-01-01"),
            (86_400, "1970-01-02"),
            // Around a leap day, in a year divisible by 400 and in one divisible by 4.
            (951_782_400, "2000-02-29"),
            (951_868_800, "2000-03-01"),
            (1_709_164_800, "2024-02-29"),
            (1_735_603_200, "2024-12-31"),
            (1_795_700_000, "2026-11-26"),
            // 2100 is no leap year.
            (4_107_456_000, "2100-02-28"),
            (4_107_542_400, "2100-03-01"),
            (253_402_300_799, "9999-12-31"),
        ] {
            assert_eq!(day(unix).as_deref(), Some(shown), "{unix}");
        }
        assert_eq!(day(0), None);
        assert_eq!(day(253_402_300_800), None);
        assert_eq!(day(u64::MAX), None);
    }
}
