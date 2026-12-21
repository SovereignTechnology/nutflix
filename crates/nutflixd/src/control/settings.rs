//! The settings the control socket changes (`docs/nfx/control.md` §4.5), kept in
//! `<state>/node-settings.json`, and what a relay URL set over the socket may be.
//!
//! The file is the node's alone. The desktop viewer keeps a `settings.json` of its own, and
//! may be started on the same directory, whose `kept.json` and `published.json` the two
//! share on purpose. The viewer's fields mean other things, and its relays are not held to
//! the rules below: neither program reads the other's settings.
//!
//! A relay URL set over the socket would otherwise let a window make the node send requests
//! to any address on this machine or its networks: `wss://` (Nostr) and `https://` (iroh)
//! only, to a host name or a public address ([`nfx_node::node::is_public`]), with no user
//! info, query or fragment. A Nostr relay's name is checked on every connection
//! ([`nfx_node::relay_class::RelayClasses::require_public`]). An iroh relay's is resolved here
//! when it is set and again at each start: iroh resolves and connects to it itself, so a name
//! that moves to a private address in between is not caught. Relays named on the command line
//! are fixed there and never checked.

use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::time::Duration;

use nfx_node::node::is_public;
use nostr_sdk::prelude::Url;
use serde::{Deserialize, Serialize};

use super::proto::limit;
use crate::keep::{self, DEFAULT_CAP};
use crate::{Error, Result};

/// The file in the node's state directory. Not `settings.json`: that name is the desktop
/// viewer's, in a directory the two may share.
pub const FILE: &str = "node-settings.json";

/// How long an iroh relay's name may take to resolve.
const RESOLVE_WAIT: Duration = Duration::from_secs(5);

/// The settings as the file keeps them. A field the file leaves out has its default: no
/// relays, [`DEFAULT_CAP`], seeding on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Stored {
    #[serde(default)]
    pub relays: Vec<String>,
    #[serde(default)]
    pub iroh_relays: Vec<String>,
    #[serde(default = "default_cap")]
    pub cap_bytes: u64,
    #[serde(default = "seeding_on")]
    pub seeding: bool,
}

fn default_cap() -> u64 {
    DEFAULT_CAP
}

fn seeding_on() -> bool {
    true
}

impl Default for Stored {
    fn default() -> Self {
        Self {
            relays: Vec::new(),
            iroh_relays: Vec::new(),
            cap_bytes: DEFAULT_CAP,
            seeding: true,
        }
    }
}

impl Stored {
    /// Read `path`; absent, the defaults. A file that is not one, or that holds a value the
    /// socket would refuse, is an error: the node does not start on settings it would not
    /// take.
    pub fn load(path: &Path) -> Result<Self> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e.into()),
        };
        let bad = |what: &str| Error::Config(format!("{}: {what}", path.display()));
        let stored: Self = object(&bytes).ok_or_else(|| bad("not a settings file"))?;
        // As the socket counts them (none is the file's default).
        let fits = |urls: &[String], most: usize| {
            urls.len() <= most && urls.iter().all(|u| u.chars().count() <= limit::URL)
        };
        if !fits(&stored.relays, limit::RELAYS)
            || !stored.relays.iter().all(|u| checked(u, "wss").is_some())
        {
            return Err(bad(
                "relays: at most 16, each a wss:// URL of a host name or public address",
            ));
        }
        if !fits(&stored.iroh_relays, limit::IROH_RELAYS)
            || !stored
                .iroh_relays
                .iter()
                .all(|u| checked(u, "https").is_some())
        {
            return Err(bad(
                "iroh_relays: at most 8, each an https:// URL of a host name or public address",
            ));
        }
        if !(limit::CAP_MIN..=limit::CAP_MAX).contains(&stored.cap_bytes) {
            return Err(bad("cap_bytes: must be 1 GiB to 1 PiB"));
        }
        Ok(stored)
    }

    /// [`Stored::save`] in two steps ([`keep::stage`]): written beside `path` and synced now,
    /// and put in its place only by [`keep::Staged::commit`]. Dropped uncommitted, `path` is
    /// as it was.
    pub fn stage(&self, path: &Path) -> std::io::Result<keep::Staged> {
        keep::stage(path, &serde_json::to_vec_pretty(self)?)
    }

    /// Write it to `path` so that a reader finds the old file or the whole new one.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        match keep::write_atomic(path, &serde_json::to_vec_pretty(self)?) {
            // In place, if perhaps not for good: it is what every reader finds now.
            Err(e) if keep::renamed(&e) => {
                crate::status!("control: settings: {e}");
                Ok(())
            }
            written => written,
        }
    }
}

/// `bytes` read as `T` from a JSON object, and from nothing else: serde would take a struct
/// from an array too, and `[]` for one with every field defaulted.
pub(crate) fn object<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Option<T> {
    match serde_json::from_slice(bytes).ok()? {
        value @ serde_json::Value::Object(_) => serde_json::from_value(value).ok(),
        _ => None,
    }
}

/// `url` parsed, when a relay set over the socket may be it: of `scheme`, with a host that
/// is a name other than `localhost` or a public address, no user info, query or fragment,
/// and no `?`, `#` or `@` anywhere. A name is not resolved here.
#[must_use]
pub fn checked(url: &str, scheme: &str) -> Option<Url> {
    if url.contains(['?', '#', '@']) || url.chars().any(char::is_whitespace) {
        return None;
    }
    let parsed = Url::parse(url).ok()?;
    if parsed.scheme() != scheme
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return None;
    }
    let port = parsed.port_or_known_default()?;
    let host = parsed.host_str()?;
    // A URL writes an IPv6 address in brackets; an IPv4 address in any spelling (`127.1`,
    // `0x7f.0.0.1`) is parsed to its usual one.
    let bare = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    let public = match bare.parse::<IpAddr>() {
        Ok(ip) => is_public(&SocketAddr::new(ip.to_canonical(), port)),
        Err(_) => {
            let name = host.trim_end_matches('.').to_ascii_lowercase();
            !name.is_empty() && name != "localhost" && !name.ends_with(".localhost")
        }
    };
    public.then_some(parsed)
}

/// A relay URL the command line gave, as `settings.get` reports it (§4.5): without its user
/// info, query and fragment, any of which may carry a token. As given when it has none of
/// them. `None` for one that is not a URL: it is not reported.
#[must_use]
pub fn shown(url: &str) -> Option<String> {
    let mut parsed = Url::parse(url).ok()?;
    if parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.query().is_none()
        && parsed.fragment().is_none()
    {
        return Some(url.to_owned());
    }
    // Neither fails for a URL with a host, the only kind that has user info to take out;
    // one it stayed in is not reported.
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    parsed.set_query(None);
    parsed.set_fragment(None);
    Some(parsed.into())
}

/// Whether every address the host of `url` (an iroh relay's, already [`checked`]) resolves
/// to now is public, and it resolves to one at least.
pub async fn resolves_public(url: &Url) -> bool {
    let (Some(host), Some(port)) = (url.host_str(), url.port_or_known_default()) else {
        return false;
    };
    let target = format!("{host}:{port}");
    match tokio::time::timeout(RESOLVE_WAIT, tokio::net::lookup_host(target)).await {
        Ok(Ok(addrs)) => {
            let addrs: Vec<SocketAddr> = addrs.collect();
            !addrs.is_empty()
                && addrs
                    .iter()
                    .all(|a| is_public(&SocketAddr::new(a.ip().to_canonical(), a.port())))
        }
        _ => false,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A password and a token for test URLs, made at run time: no credential, made up or not,
    /// is written in the source.
    pub(crate) fn made_up() -> (String, String) {
        let n = std::process::id();
        (format!("p{n:x}"), format!("t{n:x}"))
    }

    #[test]
    fn a_relay_set_over_the_socket_is_a_secure_url_of_a_public_host() {
        let (pass, token) = made_up();
        for ok in [
            "wss://relay.example.org",
            "wss://relay.example.org:7447/nfx",
            "wss://8.8.8.8",
            "wss://[2606:4700::1111]:443",
            "wss://RELAY.Example.org.",
        ] {
            assert!(checked(ok, "wss").is_some(), "{ok}");
        }
        for refused in [
            "ws://relay.example.org",
            "https://relay.example.org",
            "wss://localhost",
            "wss://LocalHost.",
            "wss://relay.localhost",
            "wss://127.0.0.1",
            "wss://127.1",
            "wss://0x7f.0.0.1",
            "wss://2130706433",
            "wss://0.0.0.0",
            "wss://[::]",
            "wss://[::1]",
            "wss://10.1.2.3",
            "wss://172.16.0.1",
            "wss://192.168.1.1",
            "wss://169.254.1.1",
            "wss://100.64.0.3",
            "wss://[fd00::1]",
            "wss://[fe80::1]",
            "wss://224.0.0.1",
            "wss://255.255.255.255",
            "wss://[::ffff:127.0.0.1]",
            "wss://[::ffff:192.168.1.1]",
            "wss://[ff02::1]",
            "wss://user@relay.example.org",
            "wss://relay.example.org/?x=1",
            "wss://relay.example.org/#top",
            "wss://relay.example.org/a b",
            "wss://",
            "relay.example.org",
            "",
        ] {
            assert!(checked(refused, "wss").is_none(), "{refused}");
        }
        for refused in [
            format!("wss://user:{pass}@relay.example.org"),
            format!("wss://relay.example.org/?token={token}"),
        ] {
            assert!(checked(&refused, "wss").is_none(), "{refused}");
        }
        assert!(checked("https://relay.example.org", "https").is_some());
        assert!(checked("https://[::1]", "https").is_none());
    }

    #[test]
    fn a_relay_from_the_command_line_is_shown_without_what_may_carry_a_token() {
        let (pass, token) = made_up();
        for (given, want) in [
            (
                "wss://relay.example.org".to_owned(),
                Some("wss://relay.example.org"),
            ),
            (
                "ws://127.0.0.1:7777".to_owned(),
                Some("ws://127.0.0.1:7777"),
            ),
            (
                format!("wss://user:{pass}@relay.example.org/nfx?token={token}#top"),
                Some("wss://relay.example.org/nfx"),
            ),
            (
                format!("wss://{token}@relay.example.org"),
                Some("wss://relay.example.org/"),
            ),
            (
                format!("https://relay.example.org/?auth={token}"),
                Some("https://relay.example.org/"),
            ),
            ("not a url".to_owned(), None),
        ] {
            assert_eq!(shown(&given).as_deref(), want, "{given}");
        }
    }

    #[tokio::test]
    async fn an_iroh_relay_must_resolve_to_public_addresses_only() {
        // Literal addresses resolve to themselves, with no lookup.
        let public = checked("https://8.8.8.8", "https").unwrap();
        assert!(resolves_public(&public).await);
        // A name that does not resolve is not taken (`.invalid` never resolves, RFC 6761).
        let nowhere = checked("https://relay.invalid", "https").unwrap();
        assert!(!resolves_public(&nowhere).await);
    }

    #[test]
    fn the_file_keeps_what_was_set_and_a_bad_one_is_an_error() {
        let dir = std::env::temp_dir().join(format!("nutflixd-settings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(FILE);
        assert_eq!(Stored::load(&path).unwrap(), Stored::default());
        let set = Stored {
            relays: vec!["wss://relay.example.org".into()],
            iroh_relays: vec![],
            cap_bytes: 5 << 30,
            seeding: false,
        };
        set.save(&path).unwrap();
        assert_eq!(Stored::load(&path).unwrap(), set);
        std::fs::write(&path, br#"{"cap_bytes": 1073741824}"#).unwrap();
        let read = Stored::load(&path).unwrap();
        assert_eq!((read.cap_bytes, read.seeding), (1 << 30, true));
        // The socket's bounds, at either end.
        for cap in [1u64 << 30, 1 << 50] {
            std::fs::write(&path, format!(r#"{{"cap_bytes": {cap}}}"#)).unwrap();
            assert_eq!(Stored::load(&path).unwrap().cap_bytes, cap);
        }
        let many = |n: usize, url: &str| serde_json::to_string(&vec![url; n]).unwrap();
        let long = format!("wss://relay.example.org/{}", "a".repeat(limit::URL));
        let bad: Vec<(String, &str)> = vec![
            (r#"{"relays": ["ws://127.0.0.1:7777"]}"#.into(), "relays"),
            (
                r#"{"iroh_relays": ["https://localhost"]}"#.into(),
                "iroh_relays",
            ),
            (
                format!(r#"{{"relays": {}}}"#, many(17, "wss://relay.example.org")),
                "relays",
            ),
            (format!(r#"{{"relays": {}}}"#, many(1, &long)), "relays"),
            (
                format!(
                    r#"{{"iroh_relays": {}}}"#,
                    many(9, "https://relay.example.org")
                ),
                "iroh_relays",
            ),
            (r#"{"cap_bytes": 0}"#.into(), "cap_bytes"),
            (
                format!(r#"{{"cap_bytes": {}}}"#, (1u64 << 30) - 1),
                "cap_bytes",
            ),
            (
                format!(r#"{{"cap_bytes": {}}}"#, (1u64 << 50) + 1),
                "cap_bytes",
            ),
            (r#"{"wallet": true}"#.into(), "not a settings file"),
            ("[]".into(), "not a settings file"),
            ("[[]]".into(), "not a settings file"),
            ("null".into(), "not a settings file"),
        ];
        for (bad, named) in bad {
            std::fs::write(&path, &bad).unwrap();
            let e = Stored::load(&path).unwrap_err().to_string();
            // Named, never the value.
            assert!(e.contains(named), "{bad}: {e}");
            assert!(
                !e.contains("127.0.0.1") && !e.contains("wallet") && !e.contains("1073741823"),
                "{e}"
            );
        }
    }
}
