//! What of a peer's SDP reaches the ICE agent. A full agent sends connectivity checks to every
//! candidate the remote SDP names, so a stranger's offer or answer decides where this node
//! sends packets. Before str0m reads one, its candidate lines are cut to those worth
//! checking: UDP, of the socket's address family, an address a peer can really have, and at
//! most [`MAX_REMOTE_CANDIDATES`], none on a well-known port. (A browser's agent checks
//! whatever a page's peer names; this is narrower.)

use std::net::{IpAddr, SocketAddr};

use str0m::Candidate;
use str0m::net::Protocol;

/// Remote candidates kept from one SDP.
pub const MAX_REMOTE_CANDIDATES: usize = 8;

/// Remote candidates on a port below this are not checked: a browser's or a node's ICE ports
/// are ephemeral or mapped ones, and a well-known port is a service a stranger's SDP would
/// point this node's checks at (DNS, NTP, SNMP, SSDP, and so on).
pub const MIN_REMOTE_PORT: u16 = 1024;

/// Whether this node, its socket at `local`, sends checks to a remote candidate at `addr`:
/// the same family, a port of at least [`MIN_REMOTE_PORT`], not unspecified, multicast,
/// broadcast, link-local or an IPv4-mapped IPv6 address, and loopback exactly when `local` is
/// loopback (a socket on loopback reaches nothing else, and one off it must not be pointed at
/// its own host).
#[must_use]
pub fn checkable(addr: SocketAddr, local: SocketAddr) -> bool {
    if addr.port() < MIN_REMOTE_PORT || addr.is_ipv4() != local.is_ipv4() {
        return false;
    }
    let ip = addr.ip();
    if ip.is_loopback() != local.ip().is_loopback() {
        return false;
    }
    match ip {
        IpAddr::V4(v4) => {
            !(v4.is_unspecified() || v4.is_multicast() || v4.is_broadcast() || v4.is_link_local())
        }
        IpAddr::V6(v6) => {
            !(v6.is_unspecified()
                || v6.is_multicast()
                || v6.is_unicast_link_local()
                || v6.to_ipv4_mapped().is_some())
        }
    }
}

/// `sdp` with its `a=candidate` lines cut to the ones [`checkable`] from `local`, UDP only,
/// at most [`MAX_REMOTE_CANDIDATES`], in their order. A line str0m cannot read (an mDNS
/// `.local` name, say) is dropped too; every other line is kept as it is.
#[must_use]
pub fn filter_candidates(sdp: &str, local: SocketAddr) -> String {
    let mut out = String::with_capacity(sdp.len());
    let mut kept = 0;
    for line in sdp.split_inclusive('\n') {
        let body = line.trim_end_matches(['\r', '\n']);
        if let Some(cand) = body.strip_prefix("a=")
            && cand.starts_with("candidate:")
        {
            let keep = kept < MAX_REMOTE_CANDIDATES
                && Candidate::from_sdp_string(cand)
                    .is_ok_and(|c| c.proto() == Protocol::Udp && checkable(c.addr(), local));
            if keep {
                kept += 1;
                out.push_str(line);
            }
            continue;
        }
        out.push_str(line);
    }
    out
}

/// Whether `sdp` describes data channels alone: it has a media section, and each is
/// `m=application`. No peer of this node has audio or video to negotiate, and str0m would work
/// through every codec and header extension such a section names, so one is refused unread.
#[must_use]
pub fn data_only(sdp: &str) -> bool {
    let mut sections = 0;
    // Split at a lone CR too: this must see every section a more lenient reader would.
    for media in sdp
        .split(['\r', '\n'])
        .filter_map(|line| line.trim_start().strip_prefix("m="))
    {
        if media.split_whitespace().next() != Some("application") {
            return false;
        }
        sections += 1;
    }
    sections > 0
}

/// The distinct IP addresses of the candidates in `sdp`, as [`filter_candidates`] left it: the
/// addresses this node's ICE agent will send checks to for that peer.
#[must_use]
pub fn candidate_ips(sdp: &str) -> Vec<IpAddr> {
    let mut out = Vec::new();
    for line in sdp.lines() {
        if let Some(cand) = line.trim_end().strip_prefix("a=")
            && cand.starts_with("candidate:")
            && let Ok(c) = Candidate::from_sdp_string(cand)
            && !out.contains(&c.addr().ip())
        {
            out.push(c.addr().ip());
        }
    }
    out
}

/// `kinds` counted, in the order each first appears and with no address: `host 1, srflx 2`,
/// or `none`. What a link that failed is logged with: which kinds of candidate it tried,
/// never where (a viewer's address is not written down).
#[must_use]
pub fn count_kinds<I: IntoIterator<Item = String>>(kinds: I) -> String {
    let mut counts: Vec<(String, usize)> = Vec::new();
    for k in kinds {
        match counts.iter_mut().find(|(name, _)| *name == k) {
            Some((_, n)) => *n += 1,
            None => counts.push((k, 1)),
        }
    }
    if counts.is_empty() {
        return "none".into();
    }
    counts
        .iter()
        .map(|(k, n)| format!("{k} {n}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The largest message the peer whose SDP this is takes on its data channels (RFC 8841 §6):
/// the `a=max-message-size` of its SCTP media section (a media-level attribute: one anywhere
/// else is not the data channels', and str0m ignores it too), 64 KiB when it names none,
/// unbounded (`usize::MAX`) at 0.
#[must_use]
pub fn max_message_size(sdp: &str) -> usize {
    let mut sctp = false;
    let mut named = None;
    for line in sdp.lines().map(str::trim_end) {
        if let Some(media) = line.strip_prefix("m=") {
            // `UDP/DTLS/SCTP`, `TCP/DTLS/SCTP` or the older `DTLS/SCTP`.
            sctp = media
                .split_whitespace()
                .nth(2)
                .is_some_and(|p| p.ends_with("SCTP"));
        } else if sctp
            && named.is_none()
            && let Some(v) = line.strip_prefix("a=max-message-size:")
        {
            named = v.trim().parse::<u64>().ok();
        }
    }
    match named {
        None => 65_536,
        Some(0) => usize::MAX,
        Some(n) => usize::try_from(n).unwrap_or(usize::MAX),
    }
}

/// The kinds of the candidates in `sdp`, as [`filter_candidates`] left it, counted by
/// [`count_kinds`].
#[must_use]
pub fn candidate_kinds(sdp: &str) -> String {
    count_kinds(sdp.lines().filter_map(|line| {
        let cand = line.trim_end().strip_prefix("a=")?;
        if !cand.starts_with("candidate:") {
            return None;
        }
        Candidate::from_sdp_string(cand)
            .ok()
            .map(|c| c.kind().to_string())
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_data_channels_are_described() {
        let data = "m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\na=mid:0\r\n";
        let video = "m=video 9 UDP/TLS/RTP/SAVPF 96\r\na=rtpmap:96 VP8/90000\r\n";
        assert!(data_only(&format!("v=0\r\n{data}")));
        assert!(data_only(&format!("v=0\r\n{data}{data}")));
        assert!(!data_only("v=0\r\ns=-\r\n"), "no section at all");
        assert!(!data_only(&format!("v=0\r\n{video}")));
        assert!(!data_only(&format!("v=0\r\n{data}{video}")));
        assert!(!data_only(&format!("v=0\r\n{video}{data}")));
        // However the lines end, and whatever the section is called.
        assert!(!data_only(
            &format!("v=0\n{data}{video}").replace("\r\n", "\n")
        ));
        assert!(!data_only(
            &format!("v=0\r{data}{video}").replace("\r\n", "\r")
        ));
        assert!(!data_only(&format!("v=0\r\n{data}m=\r\n")));
        assert!(!data_only(&format!("v=0\r\n{data}m=applications 9 x\r\n")));
    }

    #[test]
    fn max_message_size_follows_rfc_8841() {
        let m = "v=0\r\nm=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\n";
        assert_eq!(max_message_size(m), 65_536, "none named: 64 KiB");
        assert_eq!(
            max_message_size(&format!("{m}a=max-message-size:262144\r\n")),
            262_144
        );
        assert_eq!(
            max_message_size(&format!("{m}a=max-message-size:0\r\n")),
            usize::MAX,
            "0: unbounded"
        );
        assert_eq!(
            max_message_size(&format!("{m}a=max-message-size:1200\r\n")),
            1_200
        );
        // Only the SCTP media section's counts: not one at session level, nor another
        // section's.
        let session = "v=0\r\na=max-message-size:1200\r\n";
        assert_eq!(
            max_message_size(&format!("{session}{m}a=max-message-size:65536\r\n")),
            65_536
        );
        assert_eq!(max_message_size(&format!("{session}{m}")), 65_536, "none");
        let audio = "m=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=max-message-size:1200\r\n";
        assert_eq!(
            max_message_size(&format!("v=0\r\n{audio}{m}a=max-message-size:262144\r\n")),
            262_144
        );
        assert_eq!(
            max_message_size(
                "v=0\r\nm=application 5000 DTLS/SCTP 5000\r\na=max-message-size:1200\r\n"
            ),
            1_200,
            "the older proto"
        );
    }

    fn sa(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    #[test]
    fn checks_go_only_where_a_peer_can_be() {
        let lan = sa("192.168.1.5:40000");
        for (addr, ok) in [
            ("203.0.113.9:5000", true),
            ("192.168.1.9:5000", true),
            ("10.0.0.2:5000", true),
            ("203.0.113.9:0", false),
            ("203.0.113.9:53", false),
            ("203.0.113.9:1023", false),
            ("203.0.113.9:1024", true),
            ("0.0.0.0:5000", false),
            ("127.0.0.1:5000", false),
            ("169.254.1.1:5000", false),
            ("224.0.0.1:5000", false),
            ("255.255.255.255:5000", false),
            ("[2001:db8::1]:5000", false),
        ] {
            assert_eq!(checkable(sa(addr), lan), ok, "{addr}");
        }
        let lo = sa("127.0.0.1:40000");
        assert!(checkable(sa("127.0.0.1:5000"), lo));
        assert!(!checkable(sa("192.168.1.9:5000"), lo));
        let v6 = sa("[2001:db8::5]:40000");
        assert!(checkable(sa("[2001:db8::1]:5000"), v6));
        assert!(!checkable(sa("[fe80::1]:5000"), v6));
        assert!(!checkable(sa("[::ffff:192.0.2.1]:5000"), v6));
        assert!(!checkable(sa("[ff02::1]:5000"), v6));
    }

    #[test]
    fn only_checkable_udp_candidates_survive_and_at_most_eight() {
        let mut sdp = String::from("v=0\r\no=- 1 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n");
        sdp.push_str("a=candidate:1 1 udp 2113937151 abcd.local 50000 typ host\r\n");
        sdp.push_str("a=candidate:2 1 tcp 1518280447 203.0.113.9 9 typ host tcptype active\r\n");
        sdp.push_str("a=candidate:3 1 udp 2113937151 127.0.0.1 50001 typ host\r\n");
        sdp.push_str(
            "a=candidate:4 1 udp 1677729535 203.0.113.9 50002 typ srflx raddr 0.0.0.0 rport 0\r\n",
        );
        for i in 0..10 {
            sdp.push_str(&format!(
                "a=candidate:{} 1 udp 2113937151 192.168.1.{} 5000 typ host\r\n",
                10 + i,
                10 + i
            ));
        }
        sdp.push_str("a=end-of-candidates\r\n");
        let out = filter_candidates(&sdp, sa("192.168.1.5:40000"));
        let kept: Vec<&str> = out
            .lines()
            .filter(|l| l.starts_with("a=candidate:"))
            .collect();
        assert_eq!(kept.len(), MAX_REMOTE_CANDIDATES);
        assert!(kept[0].contains("203.0.113.9 50002 typ srflx"), "{kept:?}");
        assert!(
            !out.contains(".local") && !out.contains("tcp") && !out.contains("127.0.0.1 50001")
        );
        assert!(out.starts_with("v=0\r\no=- 1 2 IN IP4 127.0.0.1\r\n"));
        assert!(out.ends_with("a=end-of-candidates\r\n"));
        let ips = candidate_ips(&out);
        assert_eq!(ips[0], "203.0.113.9".parse::<IpAddr>().unwrap());
        assert_eq!(ips.len(), MAX_REMOTE_CANDIDATES, "each address once");
    }
}
