//! Ports for tests that must name one before anything binds it: a node that gets the same port
//! again after a restart, a relay that comes up late.

use std::net::{Ipv4Addr, TcpListener, UdpSocket};
use std::sync::atomic::{AtomicU32, Ordering};

/// Where the ports start, and how many there are: all below those a system hands out for port
/// 0 (32768 and up on Linux, 49152 and up elsewhere).
const FIRST: u32 = 20_000;
const COUNT: u32 = 10_000;

static NEXT: AtomicU32 = AtomicU32::new(0);

/// A port nothing holds now, over TCP or UDP, that no test running in parallel gets either.
///
/// A port taken from port 0 and let go of is the system's to hand out again: a socket of
/// another test can have it before the one it was meant for binds it (`AddrInUse`). This one
/// is outside that range, and each call in a process gives another.
pub fn free_port() -> u16 {
    // Test processes that run side by side start far apart.
    let start = std::process::id().wrapping_mul(101);
    for _ in 0..COUNT {
        let n = start.wrapping_add(NEXT.fetch_add(1, Ordering::Relaxed));
        let port = u16::try_from(FIRST + n % COUNT).unwrap();
        let at = (Ipv4Addr::UNSPECIFIED, port);
        if TcpListener::bind(at).is_ok() && UdpSocket::bind(at).is_ok() {
            return port;
        }
    }
    panic!("every port from {FIRST} on is taken");
}
