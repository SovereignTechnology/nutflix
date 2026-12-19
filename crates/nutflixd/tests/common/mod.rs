//! Shared by the daemon and STUN server tests: nostr-sdk's local relay, started so that a test
//! running in parallel cannot take its port.

use nostr_sdk::prelude as ns;

/// Starts nostr-sdk's local relay, built from `builder`, on a port no other test holds.
///
/// `LocalRelay::run` picks a random port, checks it with a bind it drops at once and binds it
/// again only later, so a test running in parallel can take the port in between (`AddrInUse`).
/// A relay keeps the port it picked, so each try builds a new one.
pub async fn run_local_relay(builder: ns::LocalRelayBuilder) -> ns::LocalRelay {
    for _ in 0..8 {
        let relay = builder.clone().build();
        match relay.run().await {
            Ok(()) => return relay,
            Err(e) if addr_in_use(&e) => {}
            Err(e) => panic!("local relay: {e}"),
        }
    }
    panic!("local relay: 8 ports in a row were taken");
}

fn addr_in_use(e: &ns::Error) -> bool {
    std::error::Error::source(e)
        .and_then(|s| s.downcast_ref::<std::io::Error>())
        .is_some_and(|io| io.kind() == std::io::ErrorKind::AddrInUse)
}
