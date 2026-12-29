//! Hash lists, content names and playlists (NFX-05 §§2–4).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::hex32::{decode, is_lower_hex};
use crate::manifest::Manifest;
use crate::namespace::VideoAddr;
use crate::{Error, Result, sha256};

/// Rendition id reserved for the metadata collection (NFX-03 §4, NFX-06 §2).
pub const RESERVED_RENDITION_ID: &str = "meta";
/// The most renditions a hash list has (NFX-05 §2): what a file channel's `have` can name
/// (NFX-10 §6.10) and a page probes.
pub const MAX_RENDITIONS: usize = 32;
/// The largest hash list, in bytes (NFX-05 §2): a packager writes none longer, and every
/// reader, origin or peer alike, reads at most this much of one.
pub const MAX_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Role {
    PlaylistMaster,
    Playlist,
    Init,
    Segment,
    Thumb,
    Subtitle,
}

impl Role {
    /// Whether a file of this role is a playlist, which NFX-05 §3 binds.
    #[must_use]
    pub fn is_playlist(self) -> bool {
        matches!(self, Self::PlaylistMaster | Self::Playlist)
    }
}

/// One content-addressed file. Field order is the wire order of the test vectors.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    pub name: String,
    pub role: Role,
    pub sha256: String,
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dur_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rendition {
    pub id: String,
    pub playlist: String,
    pub bandwidth: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codecs: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution: Option<String>,
}

/// The NFX-05 hash list: the only object a manifest anchors (by `root`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HashList {
    pub v: u64,
    pub video: String,
    pub files: Vec<FileEntry>,
    pub renditions: Vec<Rendition>,
}

impl HashList {
    /// Verify hash-list `bytes` against a manifest's `root`, address and `segs`.
    /// `root` commits to the exact bytes, so the hash is checked before anything is parsed, and
    /// the length before that: a hash list longer than [`MAX_BYTES`] is no valid one, whatever it
    /// hashes to (NFX-05 §2), as no reader would take it from a peer or an origin.
    pub fn verify(bytes: &[u8], root: &[u8; 32], video: &VideoAddr, segs: u64) -> Result<Self> {
        if bytes.len() > MAX_BYTES {
            return Err(bad(&format!(
                "{} bytes, over NFX-05's {MAX_BYTES}",
                bytes.len()
            )));
        }
        if sha256(bytes) != *root {
            return Err(bad("sha256(bytes) does not equal the manifest root"));
        }
        let list: Self = serde_json::from_slice(bytes)
            .map_err(|e| Error::HashList(format!("not a hash list: {e}")))?;
        list.check(video, segs)?;
        Ok(list)
    }

    /// [`HashList::verify`] against the manifest that anchors it.
    pub fn verify_for(bytes: &[u8], manifest: &Manifest) -> Result<Self> {
        Self::verify(bytes, &manifest.root, &manifest.addr, manifest.segs)
    }

    fn check(&self, video: &VideoAddr, segs: u64) -> Result<()> {
        if self.v != 1 {
            return Err(bad("`v` must be 1"));
        }
        if self.video != video.to_string() {
            return Err(bad("`video` does not equal the manifest's address"));
        }
        if self.files.is_empty() {
            return Err(bad("`files` is empty"));
        }
        if u64::try_from(self.files.len()).ok() != Some(segs) {
            return Err(bad("manifest `segs` does not equal len(files)"));
        }
        let mut names = BTreeSet::new();
        let mut playlists = BTreeMap::new();
        for f in &self.files {
            if f.name.is_empty() {
                return Err(bad("file with an empty name"));
            }
            // NFX-05 §2: a name is a position (licensed mode binds ciphertext to it).
            if !names.insert(f.name.as_str()) {
                return Err(bad("file names must be unique"));
            }
            if !is_lower_hex(&f.sha256, 64) {
                return Err(bad("file sha256 is not 64 lowercase hex"));
            }
            if f.dur_ms == Some(0) {
                return Err(bad("`dur_ms` must be >= 1"));
            }
            // NFX-05 §2: whichever entry a reader finds by hash, it knows a playlist for one.
            let playlist = f.role.is_playlist();
            if *playlists.entry(f.sha256.as_str()).or_insert(playlist) != playlist {
                return Err(bad("a playlist is listed under another role too"));
            }
        }
        if self.renditions.is_empty() {
            return Err(bad("`renditions` is empty"));
        }
        if self.renditions.len() > MAX_RENDITIONS {
            return Err(bad(&format!(
                "more than {MAX_RENDITIONS} renditions ({})",
                self.renditions.len()
            )));
        }
        let mut ids = BTreeSet::new();
        let mut playlist_names = BTreeSet::new();
        let mut playlist_hashes = BTreeSet::new();
        for r in &self.renditions {
            if r.id.is_empty() || r.id == RESERVED_RENDITION_ID || !ids.insert(r.id.as_str()) {
                return Err(bad(
                    "rendition ids must be unique, non-empty and not `meta`",
                ));
            }
            let Some(playlist) = self
                .files
                .iter()
                .find(|f| f.role == Role::Playlist && f.name == r.playlist)
            else {
                return Err(bad("rendition `playlist` does not name a playlist file"));
            };
            // NFX-05 §2: a playlist's content name identifies its rendition (NFX-10 §2).
            if !playlist_names.insert(r.playlist.as_str())
                || !playlist_hashes.insert(playlist.sha256.as_str())
            {
                return Err(bad("renditions must name distinct playlists"));
            }
            if r.bandwidth == 0 {
                return Err(bad("`bandwidth` must be >= 1"));
            }
            if let Some(res) = &r.resolution {
                let ok = res.split_once('x').is_some_and(|(w, h)| {
                    !w.is_empty()
                        && !h.is_empty()
                        && w.bytes().chain(h.bytes()).all(|b| b.is_ascii_digit())
                });
                if !ok {
                    return Err(bad("`resolution` must be <w>x<h>"));
                }
            }
        }
        Ok(())
    }

    /// The publisher's rendering: two-space indented JSON plus a trailing newline, the
    /// same bytes Python's `json.dumps(indent=2, ensure_ascii=False) + "\n"` produces for
    /// this structure. Only the root hash makes the bytes authoritative, not this layout.
    #[must_use]
    pub fn render(&self) -> Vec<u8> {
        let mut out = Vec::new();
        let formatter = serde_json::ser::PrettyFormatter::with_indent(b"  ");
        let mut ser = serde_json::Serializer::with_formatter(&mut out, formatter);
        self.serialize(&mut ser)
            .expect("hash list always serializes");
        out.push(b'\n');
        out
    }

    /// Resolve a content name (`<sha256-hex>.<ext>`, NFX-05 §3) to its file entry.
    #[must_use]
    pub fn resolve(&self, content_name: &str) -> Option<&FileEntry> {
        let hash = content_hash(content_name)?;
        self.files.iter().find(|f| f.sha256 == hash)
    }

    /// The files by sha256, to look up or check more than one of them.
    #[must_use]
    pub fn file_index(&self) -> FileIndex<'_> {
        // Of entries with one hash the first, as `resolve` has it.
        let files = self.files.iter().rev();
        FileIndex(files.map(|f| (f.sha256.as_str(), f)).collect())
    }

    /// The rendition whose playlist has this content name (`<sha256>.m3u8`): how a web
    /// player maps a stream to its swarm (NFX-10 §2). `None` for anything else.
    #[must_use]
    pub fn rendition_for_playlist(&self, content_name: &str) -> Option<&Rendition> {
        let hash = content_hash(content_name)?;
        let file = self
            .files
            .iter()
            .find(|f| f.role == Role::Playlist && f.sha256 == hash)?;
        self.renditions.iter().find(|r| r.playlist == file.name)
    }

    /// [`FileIndex::check_playlist`], of one playlist alone.
    pub fn check_playlist(&self, bytes: &[u8]) -> Result<()> {
        self.file_index().check_playlist(bytes)
    }

    /// [`FileIndex::check_file`], of one file alone.
    pub fn check_file(&self, role: Role, bytes: &[u8]) -> Result<()> {
        if role.is_playlist() {
            self.check_playlist(bytes)
        } else {
            check_no_playlist(bytes)
        }
    }
}

/// A hash list's files by their sha256 ([`HashList::file_index`]), for whoever looks up or checks
/// more than one: the list is gone through once, not for each of them. Whoever wrote the video
/// chose how many there are.
#[derive(Debug, Clone)]
pub struct FileIndex<'a>(BTreeMap<&'a str, &'a FileEntry>);

impl<'a> FileIndex<'a> {
    /// The file with this sha256; the first, when several entries have it.
    #[must_use]
    pub fn get(&self, sha256: &str) -> Option<&'a FileEntry> {
        self.0.get(sha256).copied()
    }

    /// [`HashList::resolve`].
    #[must_use]
    pub fn resolve(&self, content_name: &str) -> Option<&'a FileEntry> {
        self.get(content_hash(content_name)?)
    }

    /// NFX-05 §3.1: every address in a playlist is a content name listed in `files`, and the
    /// text is written the one way all players read alike. They disagree on where a line ends,
    /// where a tag begins and which attribute counts, so anything else is refused: a player
    /// could find an address in it that this check does not see.
    pub fn check_playlist(&self, bytes: &[u8]) -> Result<()> {
        let text = core::str::from_utf8(bytes).map_err(|_| Error::Playlist("not UTF-8".into()))?;
        let is_stream = |tag: &str| tag.starts_with("EXT-X-STREAM-INF");
        let mut lines = text.lines();
        if lines.next() != Some("#EXTM3U") {
            return Err(Error::Playlist("line 1 is not `#EXTM3U`".into()));
        }
        let mut before = "";
        let mut init = false;
        for (n, line) in (2u64..).zip(lines) {
            let refused = |reason: &str| Error::Playlist(format!("line {n}: {reason}"));
            let (tag, name) = read_line(line).map_err(refused)?;
            let stream = is_stream(before);
            if stream && (name.is_none() || !tag.is_empty()) {
                return Err(refused("a stream's content name belongs here"));
            }
            let listed = |name| {
                let file = self.resolve(name);
                file.ok_or_else(|| refused("not a listed content name"))
            };
            let role = name.map(listed).transpose()?.map(|f| f.role);
            let playlist = stream || tag.contains("STREAM-INF") || tag.starts_with("EXT-X-MEDIA");
            if playlist && role.is_some_and(|role| !role.is_playlist()) {
                return Err(refused("the file it names is not listed as a playlist"));
            }
            if tag == "EXT-X-MAP" {
                if role != Some(Role::Init) {
                    return Err(refused("`#EXT-X-MAP` names no init"));
                }
                if core::mem::replace(&mut init, true) {
                    return Err(refused("a second `#EXT-X-MAP`"));
                }
            }
            before = tag;
        }
        // With no line end after it, hls.js reads the end of its title as an address.
        if is_stream(before) || before == "EXTINF" && !text.ends_with('\n') {
            return Err(Error::Playlist("nothing follows its last tag".into()));
        }
        Ok(())
    }

    /// NFX-05 §4: what a file must be besides the bytes its hash names. A playlist keeps to
    /// [`FileIndex::check_playlist`]. Any other file does not begin as a playlist: a seeder
    /// serves it under any extension, so a player could be pointed at it as one.
    pub fn check_file(&self, role: Role, bytes: &[u8]) -> Result<()> {
        if role.is_playlist() {
            self.check_playlist(bytes)
        } else {
            check_no_playlist(bytes)
        }
    }
}

/// The Blossom rule (NFX-05 §4): `sha256(bytes) == expected`, checked before use or storage.
pub fn verify_file(expected_sha256_hex: &str, bytes: &[u8]) -> Result<()> {
    let expected: [u8; 32] = decode(expected_sha256_hex)
        .ok_or_else(|| bad("expected sha256 is not 64 lowercase hex"))?;
    if sha256(bytes) == expected {
        Ok(())
    } else {
        Err(bad("file bytes do not match their sha256"))
    }
}

fn bad(reason: &str) -> Error {
    Error::HashList(reason.to_owned())
}

/// The hash in a content name (NFX-05 §3): 64 lowercase hex, `.`, ASCII letters and digits.
fn content_hash(name: &str) -> Option<&str> {
    let (hash, ext) = name.split_once('.')?;
    let ok = !ext.is_empty() && ext.bytes().all(|b| b.is_ascii_alphanumeric());
    (ok && is_lower_hex(hash, 64)).then_some(hash)
}

/// A line of a playlist, read as [`FileIndex::check_playlist`] reads it (NFX-05 §3.1), so that
/// whoever looks for a name in one finds what was checked, a `URI` without quotes too: its
/// tag's name, empty when it is none, and the one address in it, which no hash list has
/// confirmed here. An error when the line is not written as §3.1 asks.
pub fn playlist_line(line: &str) -> Result<(&str, Option<&str>)> {
    read_line(line).map_err(|reason| Error::Playlist(reason.into()))
}

/// The most bytes of a tag's value that is no attribute list (NFX-05 §3.1). A player may look for
/// an attribute at every place in such a value, and a long one would hold up the page it runs in.
const MAX_PLAIN_VALUE: usize = 200;

/// A playlist's line after the first (NFX-05 §3.1): its tag's name, empty when it is none, and
/// the one address in it, for the caller to look up. An error says why the line is refused.
fn read_line(line: &str) -> core::result::Result<(&str, Option<&str>), &'static str> {
    let comment = line.starts_with('#') && !line.starts_with("#EXT");
    let tab = comment || line.starts_with("#EXTINF:");
    let odd = |c: char| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}');
    if line.contains(|c| odd(c) && !(tab && c == '\t')) {
        return Err("a control character or a line separator");
    }
    if line.rfind("#EXT").is_some_and(|at| at > 0) {
        return Err("`#EXT` after the start of the line");
    }
    if line.is_empty() || comment {
        // VLC and Kodi take some comments for tags of their own.
        return no_address(line).map(|()| ("", None));
    }
    let Some(tag) = line.strip_prefix('#') else {
        return Ok(("", Some(line)));
    };
    let (tag, value) = tag.split_once(':').unwrap_or((tag, ""));
    if !tag
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err("a tag's name is letters, digits, `-` and `_`");
    }
    if tag == "EXTINF" {
        let (number, title) = value.split_once(',').unwrap_or((value, ""));
        let (whole, part) = number.split_once('.').unwrap_or((number, "0"));
        let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        if !digits(whole) || !digits(part) {
            return Err("`#EXTINF` needs a number, then nothing or a comma and a title");
        }
        return no_address(title).map(|()| (tag, None));
    }
    if !value.contains(['=', '"']) {
        if value.len() > MAX_PLAIN_VALUE {
            return Err("a long value that is no attribute list");
        }
        return no_address(value).map(|()| (tag, None));
    }
    let mut uri = None;
    let mut rest = Some(value);
    while let Some(list) = rest {
        let (name, value, next) = attribute(list).ok_or("a malformed attribute list")?;
        no_address(value)?;
        if name == "URI" {
            if uri.replace(value).is_some() {
                return Err("more than one `URI`");
            }
        } else {
            // VLC reads a name without its digits, and ExoPlayer finds one at another's end.
            let name = name.replace(char::is_numeric, "");
            if name.ends_with("URI") || name.ends_with("X-ASSET-LIST") {
                return Err("an attribute other than `URI` names a file");
            }
        }
        rest = next;
    }
    Ok((tag, uri))
}

/// The first attribute of an HLS attribute list: name, value without its quotes, and the list
/// after the comma. `None` when it is not written exactly `NAME=value` or `NAME="value"`.
fn attribute(list: &str) -> Option<(&str, &str, Option<&str>)> {
    let (name, after) = list.split_once('=')?;
    let quoted = after.strip_prefix('"');
    let (value, rest) = match quoted {
        Some(q) => q.split_once('"')?,
        None => after.split_at(after.find(',').unwrap_or(after.len())),
    };
    let name_ok = |b: u8| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'-';
    let value_ok = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_');
    let ok = !name.is_empty()
        && name.bytes().all(name_ok)
        && (quoted.is_some() || !value.is_empty() && value.bytes().all(value_ok));
    let next = match rest {
        "" => None,
        rest => Some(rest.strip_prefix(',')?),
    };
    ok.then_some((name, value, next))
}

/// Refuse what a player could take for an address of another server: `//`, `\` (a browser reads
/// it as `/`), or a scheme, which is a word and a `:` with no space after it.
fn no_address(text: &str) -> core::result::Result<(), &'static str> {
    let in_word = |c: char| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.');
    let scheme = |at: usize| {
        let word = text[..at].rsplit(|c| !in_word(c)).next().unwrap_or("");
        word.starts_with(|c: char| c.is_ascii_alphabetic())
            && !matches!(text.as_bytes().get(at + 1), None | Some(b' '))
    };
    if text.contains("//")
        || text.contains('\\')
        || text.match_indices(':').any(|(at, _)| scheme(at))
    {
        return Err("an address where none belongs");
    }
    Ok(())
}

/// What NFX-05 §4 asks of a file that is no playlist ([`FileIndex::check_file`]).
fn check_no_playlist(bytes: &[u8]) -> Result<()> {
    if begins_as_playlist(bytes) {
        return Err(Error::Playlist("listed as another kind of file".into()));
    }
    Ok(())
}

/// Whether a player could read `bytes` as an HLS playlist: `#EXTM3U`, after nothing but white
/// space, control characters or a byte order mark, which ExoPlayer skips.
fn begins_as_playlist(bytes: &[u8]) -> bool {
    let start = bytes.iter().position(|b| *b == b'#');
    let (before, rest) = bytes.split_at(start.unwrap_or(bytes.len()));
    let skipped = |c: char| c.is_whitespace() || c.is_control() || c == '\u{feff}';
    rest.starts_with(b"#EXTM3U")
        && core::str::from_utf8(before).is_ok_and(|text| text.chars().all(skipped))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn a_hash_list_is_at_most_16_mib() {
        // NFX-05 §2: a valid hash list padded with JSON whitespace to exactly 16 MiB verifies;
        // one byte more is refused before it is hashed, though its root matches.
        let video = VideoAddr::parse("nfx:mainnet:1:salt-flats-dusk").unwrap();
        let sha = "ab".repeat(32);
        let list = HashList {
            v: 1,
            video: video.to_string(),
            files: vec![FileEntry {
                name: "p.m3u8".into(),
                role: Role::Playlist,
                sha256: sha,
                size: 1,
                dur_ms: None,
            }],
            renditions: vec![Rendition {
                id: "720p".into(),
                playlist: "p.m3u8".into(),
                bandwidth: 1,
                codecs: None,
                resolution: None,
            }],
        };
        let mut bytes = list.render();
        bytes.resize(MAX_BYTES, b' ');
        assert_eq!(
            HashList::verify(&bytes, &sha256(&bytes), &video, 1).unwrap(),
            list,
            "16 MiB exactly"
        );
        bytes.push(b' ');
        let e = HashList::verify(&bytes, &sha256(&bytes), &video, 1).unwrap_err();
        assert!(e.to_string().contains("over NFX-05"), "{e}");
    }

    #[test]
    fn a_name_is_looked_up_alike_alone_and_among_many() {
        let file = |name: &str, role, hash: &str| FileEntry {
            name: name.into(),
            role,
            sha256: hash.repeat(32),
            size: 1,
            dur_ms: None,
        };
        let list = HashList {
            v: 1,
            video: String::new(),
            files: vec![
                file("init", Role::Init, "aa"),
                file("one", Role::Segment, "bb"),
                file("the same bytes as init", Role::Segment, "aa"),
            ],
            renditions: vec![],
        };
        let index = list.file_index();
        for (name, found) in [
            (format!("{}.mp4", "aa".repeat(32)), Some("init")),
            (format!("{}.m4s", "bb".repeat(32)), Some("one")),
            (format!("{}.m4s", "cc".repeat(32)), None),
            ("bb".repeat(32), None),
        ] {
            let one = index.resolve(&name);
            assert_eq!(one.map(|f| f.name.as_str()), found, "{name}");
            assert_eq!(one, list.resolve(&name), "{name}");
        }
    }
}
