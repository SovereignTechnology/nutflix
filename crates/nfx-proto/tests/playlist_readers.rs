//! What players take for an address in a playlist that the NFX-05 §3.1 check accepts. The four
//! readers here follow the code of FFmpeg 7.1, VLC 3.0, hls.js 1.7 and ExoPlayer (Media3 1.8),
//! quirks included. In random variations of the vector's playlists none may find anything but
//! a plain file name, which stays beside the playlist on the server it came from.

#![allow(clippy::unwrap_used, clippy::expect_used)]
#![cfg(not(target_arch = "wasm32"))]

use std::collections::BTreeMap;

use nfx_proto::hashlist::HashList;
use serde_json::Value;

/// FFmpeg (`hls.c`, `ff_parse_key_value`): a line ends at LF, CR or NUL; `\` in quotes takes
/// the next character as it is; a value without quotes ends at a space.
fn ffmpeg(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    for line in text.split(['\n', '\r', '\0']).map(str::trim_end) {
        let tags = ["#EXT-X-KEY:", "#EXT-X-MAP:", "#EXT-X-MEDIA:"];
        if let Some(list) = tags.iter().find_map(|t| line.strip_prefix(t)) {
            let mut c = list.chars().peekable();
            while c.peek().is_some() {
                while c.next_if(|c| c.is_whitespace() || *c == ',').is_some() {}
                let name: String = c.by_ref().take_while(|c| *c != '=').collect();
                let mut value = String::new();
                if c.next_if_eq(&'"').is_some() {
                    while let Some(ch) = c.next_if(|c| *c != '"') {
                        value.extend(if ch == '\\' { c.next() } else { Some(ch) });
                    }
                    c.next();
                } else {
                    while let Some(ch) = c.next_if(|c| !c.is_whitespace() && *c != ',') {
                        value.push(ch);
                    }
                }
                if name == "URI" {
                    found.push(value);
                }
            }
        } else if !line.is_empty() && !line.starts_with('#') {
            found.push(line.to_owned());
        }
    }
    found
}

/// VLC (`M3U8Parser::parseEntries`, `AttributesTag::parseAttributes`): an attribute's name is
/// its capitals and dashes, whatever else stands between them, and spaces make a line.
fn vlc(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    for line in text.split('\n').map(|l| l.trim_end_matches('\r')) {
        if let Some(tag) = line.strip_prefix('#') {
            let Some((name, list)) = tag.split_once(':') else {
                continue;
            };
            let uses = ["KEY", "MAP", "MEDIA", "SESSION-KEY", "STREAM-INF"];
            if !uses.iter().any(|u| name.strip_prefix("EXT-X-") == Some(u)) {
                continue;
            }
            let mut c = list.chars().peekable();
            while c.peek().is_some() {
                let mut name: String = c.by_ref().take_while(|c| *c != '=').collect();
                name.retain(|c| c.is_ascii_uppercase() || c == '-');
                let (mut value, mut quoted) = (String::new(), false);
                while let Some(ch) = c.next() {
                    match ch {
                        '"' if quoted => break,
                        '"' => quoted = true,
                        '\\' if quoted => value.extend(c.next()),
                        ',' if !quoted => break,
                        '-'..='z' => value.push(ch),
                        _ if quoted => value.push(ch),
                        _ => {}
                    }
                }
                if name == "URI" {
                    found.push(value);
                }
            }
        } else if !line.is_empty() {
            found.push(line.to_owned());
        }
    }
    found
}

/// hls.js (`m3u8-parser.ts`, `attr-list.ts`): `.` stops at U+2028 too; a master's tags count
/// wherever they stand; what follows `#EXTINF`'s number is an address, and so is the last word
/// of its title when no line end follows.
fn hls_js(text: &str) -> Vec<String> {
    fn attributes(list: &str, found: &mut Vec<String>) {
        let mut rest = list;
        while let Some((name, after)) = rest.split_once('=') {
            let quoted = after.strip_prefix('"').and_then(|a| {
                a.match_indices('"')
                    .map(|(i, _)| i)
                    .find(|i| matches!(a.as_bytes().get(i + 1), None | Some(b',')))
                    .map(|i| (&a[..i], a.get(i + 2..).unwrap_or("")))
            });
            let (value, next) = quoted.unwrap_or(after.split_once(',').unwrap_or((after, "")));
            if ["URI", "SERVER-URI", "X-ASSET-URI", "X-ASSET-LIST"].contains(&name.trim()) {
                found.push(value.to_owned());
            }
            rest = next;
        }
    }
    let mut found = Vec::new();
    if text.contains("#EXT-X-STREAM-INF:") {
        let tags = [
            "I-FRAME-STREAM-INF",
            "SESSION-KEY",
            "CONTENT-STEERING",
            "MEDIA",
        ];
        for (i, _) in text.match_indices("#EXT-X-") {
            let tag = &text[i + 7..];
            let line = tag.split(['\r', '\n']).next().unwrap();
            if let Some((name, list)) = line.split_once(':')
                && tags.contains(&name)
            {
                attributes(list, &mut found);
            } else if line.starts_with("STREAM-INF:") {
                let mut after = tag[line.len()..].split(['\r', '\n']);
                let next = after.find(|l| !l.is_empty() && !l.starts_with('#'));
                found.extend(next.map(str::to_owned));
            }
        }
        return found;
    }
    let mut rest = text;
    while let Some(at) = rest.find(|c: char| !c.is_whitespace()) {
        rest = &rest[at..];
        let dot = |s: &str| {
            s.find(['\r', '\n', '\u{2028}', '\u{2029}'])
                .unwrap_or(s.len())
        };
        if let Some(info) = rest.strip_prefix("#EXTINF:") {
            let info = info.trim_start_matches(|c: char| c.is_ascii_digit() || c == '.');
            rest = info;
            if let Some(title) = info.strip_prefix(',') {
                let end = dot(title);
                // The title ends at the white space after it, or else at the last in it.
                rest = match title[end..].is_empty() {
                    false => &title[end..],
                    true => title
                        .rfind(char::is_whitespace)
                        .map_or(info, |i| &title[i..]),
                };
            }
        } else if rest.starts_with('#') {
            let line = &rest[..dot(rest)];
            if let Some((_, tag)) = line.split_once("#EXT-X-")
                && let Some((_, list)) = tag.split_once(':')
            {
                attributes(list, &mut found);
            }
            rest = &rest[line.len()..];
        } else {
            let end = rest.find(['\r', '\n']).unwrap_or(rest.len());
            found.push(rest[..end].to_owned());
            rest = &rest[end..];
        }
    }
    found
}

/// ExoPlayer (`HlsPlaylistParser`): a tag needs no `:`, the first `URI="` in it counts, and
/// whatever line follows a stream's tag names the stream.
fn exoplayer(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut stream = false;
    let lines = text.split(['\n', '\r']).map(str::trim);
    for line in lines.filter(|l| !l.is_empty()) {
        if stream || !line.starts_with('#') {
            found.push(line.to_owned());
        } else {
            for name in ["URI=\"", "X-ASSET-LIST=\""] {
                let value = line
                    .split_once(name)
                    .filter(|_| line.starts_with("#EXT-X-"));
                found.extend(value.and_then(|(_, v)| Some(v.split_once('"')?.0.to_owned())));
            }
        }
        stream = !stream && line.starts_with("#EXT-X-STREAM-INF");
    }
    found
}

/// What the players above read differently, and addresses to hide with it, `|` between them.
const PIECES: &str = "https://tracker.example/x|https:tracker.example/x|//tracker.example/x|\
    \\\\tracker.example/x|https://tracker.example/x|../x|\n|\r|\r\n|\0|\u{b}|\u{85}|\u{2028}|\
    \u{feff}|\t| |\\|\"|\"|\"|,|,|=|:|#|# |#EXTINF:2,|#EXTINF:2|#EXT-X-KEY:METHOD=AES-128,|\
    #EXT-X-KEY |#EXT-X-MAP:|#EXT-X-MEDIA:TYPE=AUDIO,|#EXT-X-STREAM-INF:BANDWIDTH=1|\
    #EXT-X-I-FRAME-STREAM-INF:|#EXT-X-CONTENT-STEERING:|#EXT-X-DATERANGE:ID=\"a\",|URI=|\
    URI=\"|URI =|U1RI=\"|SERVER-URI=\"|X-ASSET-URI=\"|X-ASSET-LIST=\"|A=\"";

#[test]
fn no_player_finds_an_address_the_check_did_not_see() {
    let v: Value =
        serde_json::from_str(include_str!("../../../spec/test-vectors/hashlist.json")).unwrap();
    let list: HashList = serde_json::from_value(v["hashlist"].clone()).unwrap();
    let mut texts: Vec<&str> = Vec::new();
    for text in v["playlists"].as_object().unwrap().values() {
        texts.push(text.as_str().unwrap());
    }
    for case in v["valid_playlists"].as_array().unwrap() {
        texts.push(case["playlist"].as_str().unwrap());
    }
    let pieces: Vec<&str> = PIECES.split('|').collect();
    // xorshift64: the same cases every run.
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut pick = move |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        usize::try_from(seed >> 33).unwrap() % n
    };
    let (mut accepted, mut found) = (0u32, BTreeMap::new());
    for _ in 0..200_000 {
        let mut text = texts[pick(texts.len())].to_owned();
        for _ in 0..=pick(2) {
            // Half of them at the start or the end of a line, where tags and names are.
            let at = match pick(4) {
                0 => text.match_indices('\n').map(|(i, _)| i).nth(pick(8)),
                1 => text.match_indices('\n').map(|(i, _)| i + 1).nth(pick(8)),
                _ => None,
            };
            let mut at = at.unwrap_or_else(|| pick(text.len()));
            while !text.is_char_boundary(at) {
                at -= 1;
            }
            let piece: String = (0..=pick(4)).map(|_| pieces[pick(pieces.len())]).collect();
            text.insert_str(at, &piece);
        }
        if list.check_playlist(text.as_bytes()).is_err() {
            continue;
        }
        accepted += 1;
        for (player, read) in [
            ("FFmpeg", ffmpeg as fn(&str) -> Vec<String>),
            ("VLC", vlc),
            ("hls.js", hls_js),
            ("ExoPlayer", exoplayer),
        ] {
            for address in read(&text) {
                if address.contains(['/', '\\', ':']) {
                    found.entry(player).or_insert((address, text.clone()));
                }
            }
        }
    }
    assert!(accepted > 2_000, "only {accepted} were accepted");
    assert!(found.is_empty(), "{found:#?}");
}
