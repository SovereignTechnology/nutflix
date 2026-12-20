# Pre-push review: iroh 1.5.0, iroh-blobs 0.105.0, iroh-gossip 0.103.0 (branch `deps/iroh-1-4`, 2026-12-19)

Supersedes the 1.4.2 round (`2026-11-19-iroh-1-4-pre-push.md`) for the versions; its notes on
library defaults still hold and are not repeated here.

- **Scope:** main (4af2756) merged in, then one re-pin: `crates/Cargo.toml` (iroh and iroh-relay
  `1.5.0`), `crates/desktop/Cargo.toml` (iroh `1.5.0`), both lock files, and the money-lock pin
  lines the lock change moves. Carried from the 1.4 round: iroh-blobs `0.105.0`, iroh-gossip
  `0.103.0`, nfx-node's `portmapper` requirement `0.20.2` (the lock takes 0.20.3), the one
  import in `nfx-node/src/gossip.rs`, and the two stale `deny.toml` entries removed.
- **How the locks moved:** `cargo update -p <crate> --precise <version>` in both locks for iroh,
  iroh-relay, iroh-dns, iroh-base and noq/noq-proto/noq-udp (1.5.0 each), iroh-blobs 0.105.0,
  iroh-gossip 0.103.0, portmapper and netwatch 0.20.3, tokio 1.54.1. Every other version that
  moved was then tried back at main's version; only one could go back (`ctutils`), the rest are
  required by the crates above. iroh 1.6 and 1.7 exist; the 1.5 series is the target because
  pear's iroh helper moves to 1.5.0.

## Supply chain (both locks)

- 27 package-versions are new across the two locks. Every one comes from crates.io, carries a
  checksum equal to the index's, and is not yanked; none is from git or a path. No unchanged
  version changed its checksum.
- Publishers (crates.io API): the iroh maintainers for the iroh family, `irpc`, `n0-error`,
  `bao-tree`, `netwatch`, `portmapper`, `noq` and `tokio-rustls-acme`; the tokio maintainer for
  `tokio` and `tokio-util`; each upstream's own maintainer for `igd-next`, `lru`, `netdev`,
  `netlink-proto` and `simple-dns`. `libc` shows no publisher (published by its CI).
- Two crates now have two versions in the tree: `simple-dns` 0.13.1 (iroh 1.5 and iroh-dns 1.5)
  beside 0.12.0 (n0-dns-resolver), and `lru` 0.19.2 (iroh-relay 1.5) beside 0.18.5
  (n0-dns-resolver, nostr-sdk).

## Money lock

- The same two pinned crates move as in the 1.4 round, both forced: `tokio` 1.53.3 → 1.54.1
  (iroh-gossip 0.103 requires `^1.54`; 1.54.0 is yanked) and `libc` 0.2.189 → 0.2.191
  (iroh-blobs 0.105 requires `^0.2.190`). `locked.py facts` reports exactly those two
  `money-dep` lines changed; the two `money-build` lines follow. Four lines in
  `crates/ci/locked-compiled.txt`, one hash line in `crates/ci/locked.sha256`.
  **A maintainer reads this diff before merge.**

## Wire compatibility

Against released nodes (main: iroh 1.2.0, iroh-relay 1.2.0, iroh-blobs 0.103.1, iroh-gossip
0.101.0) and pear's iroh helper (iroh 1.5.0 with iroh-blobs 0.103.1 in pear's dependabot #179).
Each crate's sources were taken from crates.io, checked against the index checksum, and diffed.

- **ALPNs unchanged.** Blobs: `iroh_blobs::ALPN` is `/iroh-bytes/4` in 0.103.1 and 0.105.0
  (`src/protocol.rs:406`). Gossip: nfx sets its own, `nfx/gossip/1`, through
  `Gossip::builder().alpn(..)` (`nfx-node/src/node.rs`); the builder keeps `alpn()` in 0.103.
  iroh-gossip's own default stays `/iroh-gossip/1` (the constant was renamed `GOSSIP_ALPN` →
  `ALPN`; nfx uses neither). QUIC address discovery stays `/iroh-qad/0` (iroh-relay).
- **iroh-blobs.** `src/protocol.rs` is byte-identical between 0.103.1 and 0.105.0. The one wire
  change is in `src/protocol/range_spec.rs`: the 0.105 decoder rejects range specs that are not
  in canonical form (a zero width or offset delta after the first, an overflowing boundary, a
  repeated spec). The encoder is the same in both versions. For the requests nfx and pear's
  helper build, `GetRequest::blob_ranges` (`nfx-node/src/fetch.rs`, pear's
  `crates/iroh-helper/src/node.rs`), it emits only canonical forms (`from_ranges_inner` skips
  repeats; `RangeSpec::new` takes normalised ranges), so a released node's or pear's helper's
  requests still decode. One encoder output is not canonical: `GetManyRequest`'s
  `FromIterator` with no hashes builds `[(0, all), (0, empty)]`, a zero offset delta after the
  first, which 0.105 rejects whichever version encoded it. Neither nfx nor pear's helper sends
  a `GetManyRequest`. A 0.105 request decodes in 0.103 as before. Provider-side changes (hash
  sequences read lazily, a failed request stops the stream with an error code) change no
  message format. All 77 serde types were diffed: the rest of the changes are the local RPC
  (`api/proto.rs`) and the store's own metadata (`store/fs/meta/run.rs`), neither on the peer
  wire.
- **iroh-gossip.** The framing is the same in 0.101 (`net/util.rs`) and 0.103 (`net/wire.rs`): a
  big-endian u32 length, then postcard. The stream header gains a flag byte,
  `(topic, HANDLES_CLOSE)`; the old reader ignores the trailing byte and the new one reads the old
  header (upstream test `stream_header_works_across_versions`). Every serde type under `proto/`
  is identical except local configuration (`Ttl`/`Round` fields read as `u16`, never sent) and
  `PeerData`, moved to its own module with the same layout. The address info carried in
  `PeerData` (`AddrInfo`) has the same fields.
- **iroh, iroh-base, iroh-relay.** iroh-base's serde types (endpoint addresses, the inputs of
  tickets) are identical between 1.2.0 and 1.5.0, and iroh-tickets stays 1.0.0, so the
  `BlobTicket` string form of NFX-06 §2 is unchanged (the `tickets.json` vectors pass).
  iroh-relay's `protos/handshake.rs` and `protos/common.rs` are identical; `protos/relay.rs`
  now counts the frame-type byte in its frame-size check, matching what a client's
  `encoded_len()` already counts; `protos/streams.rs` fixes websocket pong flushing. Its 17
  serde types are identical.

## Behaviour that moved

- iroh 1.5 keeps a relay URL's path prefix (iroh #4617). The relays nfx is given have no path,
  so nothing changes for them.
- iroh-relay 1.5: an empty datagram no longer disconnects the recipient, and a packet that cannot
  be encoded is dropped instead of closing the receive side.

## Not proven here

- No run against a released node binary or against pear's helper; compatibility rests on the
  diffs above and on this branch's own tests (two nodes of the new versions).
- NFX-11 §4 pinned iroh-blobs to 0.103.x and iroh-gossip to 0.101.x, and moves the three
  iroh crates together as one NFX-11 edit. The maintainer decided (2026-12-20) that this branch
  makes that edit: §4 now names 0.105.x and 0.103.x, with the comparison above as its reason.
  It also declares the previous series wire-compatible, which NFX-06 §5 now allows (the
  maintainer's pick, 2026-12-20).
- An existing `blobs.db` (nfxd's `--state`) written by 0.103 opening under 0.105, which adds a
  run record to the store's metadata, is not tested: every test here starts from an empty store.
