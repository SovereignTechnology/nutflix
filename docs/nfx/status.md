# nfx status — the resume point for this repository

**This file, not the demo's `docs/status.md` or the session handoffs (not published), is where work here
resumes.** Those describe the Pear demo, which lives in its own repository.

The demo was mirrored here, read-only, until 2026-10-11, when the mirror was removed (ADR 0008,
amendment of that date); its last snapshot stays under the tag `demo-base`. The sections below
that are dated before then (A0, its verification table, the 2026-09-24 CI run) speak of the mirror,
of the `demo` remote and of the add-only check as they stood: none of the three exists now, and
`crates/ci/check.sh` no longer has an add-only step.

This repository is public, and since `c07be45` (2026-09-28) its CI runs on GitHub Actions:
`.github/workflows/ci.yml`, as two jobs, `lock` and `check`, and beside it `depth.yml` (coverage,
rust-forward), `zizmor.yml`, `nightly.yml` (advisories, miri), `release.yml` and
`nfx-nat-browsers.yml`. `crates/ci/gitlab-ci.yml` holds `ci.yml`'s two jobs for GitLab and is a
dormant twin: it runs nothing. What the sections below say of the private
GitLab project, of GitLab CI and of its shared runner is as it stood before that.

Updated 2026-12-01 · `main` = `66e086d` · plan: ADR 0008 + `spec/` · Phase A and M1 complete · no spec document frozen before 0.10.0

## Since 2026-11-09

The log below stops on 2026-11-09. This section lists what landed after it, one line each;
the release notes and decision records have the detail. Releases 0.1.0 to 0.1.2 are tagged
and published. 0.1.3 was not published on its own: its changes ship in 0.1.4. 0.1.4 was cut
on 2026-12-01 at `78eb6a8` and tagged, but it was not published and not signed: its release draft and
a rebuild of the same commit gave two different binaries. 0.1.5 is the 0.1.4 changes, built reproducibly, and the
next release after it is [0.2.0](releases/v0.2.0.md).

- **2026-11-06, [0.1.0](releases/v0.1.0.md)** (published): the first release, the headless
  node and the packager prebuilt for linux-x64, free video only.
- **2026-11-07, [0.1.1](releases/v0.1.1.md)** (published): the scoped relay's NIP-50 search
  matches a manifest's title.
- **2026-11-16, [0.1.2](releases/v0.1.2.md)** (published): the node serves browsers
  through NATs with Nostr relays as the only signaling path (the mesh endpoint, NFX-10 §6);
  a STUN responder; seeders that hold only some renditions; one rendition by default; the
  browser player as a library.
- **2026-11-19, [0.1.3](releases/v0.1.3.md)** (not published on its own; it ships in 0.1.4):
  a scoped relay may carry mesh signaling (kind 25050, `--embed-relay-mesh`), by an
  amendment of frozen NFX-04 in place.
- **2026-12-01, [0.1.4](releases/v0.1.4.md)** (cut at `78eb6a8`; first written up on
  2026-11-25 at `226fd79`, then re-cut, #148): the embedded relay keeps its
  manifests across a restart (`--state`); STUN servers are found over Nostr, with the
  node's `stun` subcommand; stats for nerds; an opt-in remote candidate filter in the web
  library; and everything in the list below, which merged between those two commits.
  Decision records [0106](../decisions/0106-relay-manifest-persistence.md),
  [0107](../decisions/0107-stun-from-nostr-creator-or-fallback.md) and
  [0108](../decisions/0108-stun-at-your-own-relays.md).

- **2026-12-02, [0.1.5](releases/v0.1.5.md)** (cut from `release/0.1`, which is 0.1.4's commit `78eb6a8`
  plus the release commit; not on main): 0.1.4 built reproducibly, with `codegen-units = 1` in the
  workspace's release profile. Main carries the same profile line and the notes.

Merged after the first 0.1.4 release commit (`226fd79`) and before the re-cut, so part of 0.1.4:

- **2026-11-25, NFX-17, seeder lookup, Draft** (#119, `4b6095c`;
  [NFX-17](../../spec/nfx-17-seeder-lookup.md), decision record
  [0105](../decisions/0105-seeder-lookup.md)): a viewer that presses Play asks who seeds a
  video and seeders answer at once (kind 20465), and every viewer fetches each file from
  ranked sources with failover.
- **2026-11-25, nostr-sdk and nostr 0.45.6** (#123, `a821a45`;
  [`crates/Cargo.toml`](../../crates/Cargo.toml)): the requirement names the nostr-sdk the
  lock already resolved (the 0.45.4 it asked for is yanked), and `nostr` goes from 0.45.5
  to 0.45.6 in both lock files, for its constant-time NIP-44 check.
- **2026-11-25, the mesh endpoint says why a link never opened** (#122, `b775a3b`;
  [`mesh/mod.rs`](../../crates/nfx-node/src/mesh/mod.rs)): the stage it reached, and how
  many candidates of each kind each side named. No address is logged.
- **2026-11-26, a test fix** (#125, `93f52f4`;
  [`fetch.rs`](../../crates/nfx-node/src/fetch.rs)): the transfer-log test accepts any
  local path to the seeder's socket.
- **2026-11-26, `NodeConfig::public_addrs_only`** (#128, `5dc52ba`;
  [`node.rs`](../../crates/nfx-node/src/node.rs)): a node that sets it never publishes a
  direct address that is not public. Off by default, and `nutflixd run` leaves it off.
- **2026-11-26, peers first in the web player** (#126, `481bb30`; decision record
  [0109](../decisions/0109-browsers-take-segments-from-peers-first.md)): `segmentSource`
  can take segments from peers first, with HTTPS as a rescue or not at all (`https-first`
  stays the default), and the player says when WebRTC is blocked.
- **2026-11-26, a dead relay or STUN server no longer stops playback** (#130, `3d96bcc`;
  [`relay_share.rs`](../../crates/nfx-node/src/relay_share.rs)): the web player reopens a
  beacon subscription that ended and stops waiting on a STUN server that never answers;
  `nutflixd` takes a host name in `--mesh-stun` and sends each video's beacon to every
  `--relay` within a share of that relay, backing off when the relay says it is rate-limited.
- **2026-11-26, NFX-18, keeping and seeding what is watched, Draft** (#129, `2119bea`;
  [NFX-18](../../spec/nfx-18-keeping.md), decision record
  [0110](../decisions/0110-keep-and-seed-what-is-watched.md)): a watcher may keep what its user
  watches or downloads and seed the renditions it holds, behind a notice and one switch;
  NFX-12 gains an optional `renditions` on the `hyperdht` endpoint. Spec and vectors only: no
  node or viewer does it yet.
- **2026-11-27, private addresses only to a node's own relays** (#134, `56b913e`; decision
  record [0114](../decisions/0114-private-addresses-only-to-own-relays.md), NFX-03 §4): a
  beacon, ticket or lookup answer sent to a relay reached at a public address names only
  public and configured external addresses; the full list goes only to relays reached at a
  private one. `nutflixd run --public-addrs-only` is for an embedded relay behind a proxy.
- **2026-11-30, `nostr` 0.45.8, `nostr-sdk` 0.45.7 and curve25519-dalek 5.1.0** (#150,
  `d6a7117`; [`crates/Cargo.toml`](../../crates/Cargo.toml)): the 0.45.6 versions of both
  nostr crates were yanked, and RUSTSEC-2026-0620 names curve25519-dalek 5.0.0. The desktop
  lock gains the two packages #134 added and cookie 0.18.3 (RUSTSEC-2026-0594).
- **2026-11-30, lookup answers draw on the relay share** (#152, `5a1d7ef`;
  [`relay_share.rs`](../../crates/nfx-node/src/relay_share.rs), NFX-17 §3): a tell goes to a
  relay only within this key's share of it, at most 15 a minute, and a relay that answers
  `rate-limited:` or `blocked:` pauses tells and beacons to it, from 1 minute doubling to 30.

Merged after the 0.1.4 cut (`78eb6a8`), so part of 0.2.0, whose [notes](releases/v0.2.0.md) have
the full list:

- **2026-12-01, new names** (#138): the node `nfxd` is `nutflixd`, the packager `nfx-package` is `nutflix-package`
  and the viewer `nfx-desktop` (`crates/desktop`) is `nutflix-viewer`; this repository is
  `nutflix` on GitHub, and on Nostr its identifier stays `nfx`. The protocol is still NFX and
  the library crates keep their `nfx-` names. From 0.2.0 a release's tarball is
  `nutflixd-<version>-linux-x64.tar.gz` and its signed notice carries `d` = `nutflixd`. The
  living documents were checked against the tree in the same change.
- **2026-12-01, nothing is frozen before 0.10.0** ([`spec/README.md`](../../spec/README.md)):
  NFX-01 to NFX-06 return from Frozen to Draft by the maintainer's decision of 2026-11-27; no
  rule changes with it. Until 0.10.0 a spec change is an edit in place with a changelog line.
- **A `blocked:` answer to a tell pauses only tells** (#156, decided 2026-12-02;
  [`relay_share.rs`](../../crates/nfx-node/src/relay_share.rs), NFX-03 §7, NFX-17 §3 and §4,
  record 0111): it pauses tells to that relay on a count of its own, which an accepted tell
  ends, and beacons go on within their share. A `rate-limited:` answer to either, and a
  `blocked:` answer to a beacon, still pause both. It changes the 2026-11-30 entry above on
  what a `blocked:` answer pauses.

## Since 2026-10-25

**M2's code on `main` has still not moved.** The audit loop goes on on its own branches: the
thirty-fifth round is pushed as `m2/r35` and waits for sovtech to read its code before the
re-pin ([Next](#next), item 9). What `main` gained is in the bullets below.

- **[ADR 0103](../decisions/0103-meet-over-iroh.md), accepted 2026-10-27** (#9, `29019d2`):
  nfx and nutflix-pear meet over iroh (NFX-06). nutflix-pear speaks iroh beside HyperDHT
  through a thin Rust iroh helper in its own repository, spawned by the Bare worker and
  framed over stdio. The helper only moves bytes: NFX-05 parsing, every sha256 check, the
  file store, beacons, NFX-07 and every money decision stay in JS. nfx does not speak
  HyperDHT, so ADR 0101's nfx-side HyperDHT work is dropped. The spike comes first, in
  nutflix-pear's CI.
- **[ADR 0104](../decisions/0104-channel-payments-and-seeder-ratings.md), accepted
  2026-11-03** (#11 and #12, `22ce897`), after nostr-vpn's paid exits:
  - a Spilman channel rail as a new additive Draft, NFX-15, beside NFX-07's bearer payments,
    which it upgrades from for a seeder used again;
  - opt-in seeder ratings as NFX-16;
  - cross-mint transfer as wallet policy, and billing per verified range on iroh;
  - no credit by trust (§6.4).

  sovtech's answers (§6) set the defaults: a channel after 32 bearer-paid files to one
  seeder, a 6 h lifetime, capacity at most an hour of playback, and change handed back.
  **Spike S6 passed** ([`spikes/s6-spilman.md`](spikes/s6-spilman.md); `crates/spikes/s6-spilman`,
  its own workspace outside CI). It used a real CDK 0.18 mint and nostr-vpn's channel code,
  with 500 files at 1 sat:
  - 0 mint calls while streaming;
  - 5 sat in fees against 163 for bearer payments at window 8;
  - break-even at 13 files on fees and 21 on mint calls;
  - iroh-blobs counts only verified 16 KiB leaves.

  NFX-15 waits for NFX-07's freeze and M2.1.
- **[NFX-16](../../spec/nfx-16-seeder-ratings.md), seeder ratings, Draft** (#14, `e6cf849`):
  nostr-social-memory's kind 7368 rating record with scope `nfx.seeder`, one `n` tag and a
  30-day `expiration`.
  - It lives on general relays (NFX-04's scoped relays reject the kind).
  - Publishing is off by default.
  - Scoring admits the user, their follows and trusted authors, less mutes; the newest
    rating per author and seeder wins; 0 withdraws a rating.
  - A seeder never uses ratings for credit.
  - Vectors: `ratings.json` (3), `ratings-invalid.json` (23), `ratings-scoring.json` (15
    events), generated by `spec/test-vectors/ratings.py`, a reference reader and scorer.
  - The library's own reader reads every valid vector identically and accepts 12 of the 23
    invalid ones; NFX-16 is stricter on purpose.
- **NFX-16's first implementation, read-only** (#16): `nfx-proto`'s `rating` module reads and
  scores every vector exactly as `ratings.py` does, natively and on `wasm32`. With
  `--rating-root` and `--general-relay`, `nutflixd` orders the seeders it pulls from by the trusted
  score of the user's circle, refreshed hourly: after cooldown and relay-before-gossip, so a
  score never rescues a failing seeder. Off by default; publishing ratings is not built.
  The desktop viewer has the same settings (#17): the user's npub (never bare hex, which a
  pasted secret key would pass for), general relays and more trusted npubs. `nutflixd` and the
  app refuse an nsec given as a rating key without repeating it.
- **`nutflixd --iroh-relay-ca <pem>`:** a network whose iroh relays use a private CA, such as
  the nutflix-pear exit run's test network (ADR 0103 §3), can be reached through them. The
  file's CA certificates (at most 4 in all, 8 KiB each, 64 KiB a file, any other PEM block
  refused) are trusted for the relays' TLS beside the compiled-in Mozilla roots
  (`NodeConfig::relay_cas`). Refused without `--iroh-relay`. It changes which relay
  certificates are trusted, never how peers authenticate each other. Proved by a relay-only
  fetch through a TLS relay with a self-signed CA: it fails without the CA, and succeeds with
  it, every file under its sha256.
- **A seeder behind a NAT or a DNAT** (`nutflixd --iroh-bind`, `--iroh-external`): #30's case of a
  seeder with a public UDP port, which needs no iroh relay.
  - `--iroh-bind ip:port` binds the iroh endpoint's UDP socket to a fixed port that a router
    or a DNAT can forward (`NodeConfig::bind_addr`), in place of a random one.
  - `--iroh-external ip:port` (repeatable, at most 4, needs `--iroh-bind`) names the public
    address in front of it (`NodeConfig::external_addrs`). Tickets and beacons carry it as
    given, and no other direct address unless it is public: `nfx_node::node::is_public`
    fails closed, leaving out private, shared, loopback, link-local, unique-local,
    documentation and the other special-purpose blocks. So the host's interface addresses
    never reach a relay. Peers that are already connected still learn them from iroh's own
    NAT traversal and from gossip peer data.
  - Proved by a fetcher with no relay and no address book that fetches the test video from a
    seeder bound on every interface through its external address alone, every file under
    its sha256 (`crates/nfx-node/tests/external_addr.rs`).
- **An iroh relay is never required to seed** (the principle on #30: client to client, or
  client to Nostr relay to client). Beacons are now made from the node's current address, so
  their tickets name a relay that connects after seeding started; before, tickets were fixed
  at seeding and a relay missed in the first 10 s was missing from them until a restart.
  With `--iroh-external`, `nutflixd` seeds at once. Without it, it waits at most 60 s
  (`RELAY_WAIT`) for an `--iroh-relay` so that its first beacons name it (each video is
  `AwaitingRelay` meanwhile, naming the relay), then seeds without it and warns. Proved by a
  seeder with an external address and a dead relay (seeds at once), one whose relay never
  comes up (seeds after the wait, announcing its direct addresses), one whose relay comes up
  during the wait (a relay-only fetcher fetches through its tickets), and a node whose relay
  connects after seeding (its next beacon's tickets name it).
- **A long video fetches over a slow relay, and a failed fetch resumes.** One collection
  transfer had a fixed 120 s, so `nutflixd --fetch` of a 963-file, 652 MiB video through an iroh
  relay (4 MiB/s a client, at least 163 s) timed out, threw its progress away and started
  over, forever. Now the deadline grows with the work: 120 s to connect and fetch the hash
  list, then 1 s per file plus its size at 1 MiB/s (`FETCH_PER_FILE`, `FETCH_FLOOR_RATE`), at
  most 30 s a file. Worst case, N files of B bytes are cut off 120 s + N s + B / 1 MiB/s after
  the start (about 29 minutes for that video), and a seeder that stalls is still dropped
  after 30 s (`MEMBER_TIMEOUT`). Files already in the store, each verified when stored, are
  not fetched again, so a retry goes on where the failed attempt stopped. Proved scaled down:
  a transfer paced past its base deadline completes (and fails under a fixed cap), retries
  that each time out still finish by resuming, and a peer that never answers is cut off by
  the member limit.
- **Dependencies:** crates.io yanked two versions on our locks, and cargo deny failed the
  check job on them. Neither crate is in the money closure, so neither lock needed a re-pin.
  - #10 (`cf9788a`): crypto-bigint 0.7.6 → 0.7.9. RUSTSEC-2026-0387's fix is kept.
  - #13 (`0f86e9a`): nostr-sdk 0.45.4 → 0.45.6. 0.45.0 to 0.45.5 were yanked over a
    verification-cache bypass; 0.45.6 binds each cache entry to the event's signature.
    nfx-node and nutflixd read beacons through this client.
- **A bridge behind a DNAT, and its connection cap** (`nutflixd --bridge-public`,
  `--bridge-max-peers`).
  - The bridge's address is its one ICE candidate, and str0m answers a browser's checks only
    at a local candidate, so a bridge behind a DNAT told browsers its private address.
    `--bridge-public ip:port` (needs `--bridge`) is now the candidate browsers are told, and
    what the bridge takes their packets as sent to (`BridgeConfig::public`); `--bridge` stays
    the address it binds.
  - `--bridge-max-peers n` (1 to 1024, default 64) caps the browser connections it holds at
    once. Each may queue 16 MiB, so this bounds the bridge's memory on a small host. One
    swarm still takes at most 16 (or all, when the cap is lower): a small bridge usually
    serves few videos, and a per-swarm share scaled down with the cap would turn their
    viewers away while connections sat free.
  - Proved in memory by a str0m browser and the bridge's own answering code: told a public
    address and bound on another, the data channel opens; taking packets as sent to the bound
    address, as before, it never does. The cap is proved at both limits.

## Since 2026-10-19

**M2's code has not moved since the thirty-first audit** (merged as `0b69f8a`). sovtech took
the decisions it left on 2026-10-25 ([`m2-plan.md`](m2-plan.md), "Decided"); making them is the
thirty-second round's work ([Next](#next)). What changed meanwhile is the interop with the
desktop app and the dependency tree.

- **nutflix-pear ⇄ nfx on one network** ([ADR 0101](../decisions/0101-nutflix-pear-interop.md),
  Phase 0 done):
  - **NFX-12 is rewritten** as files over Protomux on HyperDHT, with its vectors (#2,
    [`spec/nfx-12-hyperdht.md`](../../spec/nfx-12-hyperdht.md)). The Hypercore profile it replaces is gone.
  - **[ADR 0102](../decisions/0102-creator-share.md)** proposes a creator share on open videos,
    the creator's receipt before `ack` (#3); it waits for NFX-07's freeze, and would go in a new
    Draft, NFX-14, beside the frozen texts.
  - **Spike S5′ failed** (#4, [`spikes/s5-hyperdht.md`](spikes/s5-hyperdht.md)): peeroxide 1.7.3,
    the one Rust HyperDHT, does not serve Node peers, fails behind NATs, and has its own security
    findings. Its workflow now runs only by hand (#6).
  - **sovtech chose the course on 2026-10-25** (ADR 0101 §4, the spike record's third):
    nutflix-pear speaks iroh as well, beside HyperDHT, and stays a Pear app (the Pear runtime,
    its `pear://` address); nfx meets it over iroh and does not speak HyperDHT. How the desktop
    app runs iroh is the next decision record's. nutflix-pear's NFX codec, NFX-12 transport,
    CMAF packager and NFX file store are on its `main`.
- **Dependencies:** every RustSec advisory published since is fixed or recorded.
  - #5: rustls-webpki 0.103.16 and webpki-roots/webpki-root-certs 1.0.10
    (RUSTSEC-2026-0381/0382/0383).
  - #6 (`d53b682`): tokio 1.53.3, ctutils 0.4.5 and crypto-bigint 0.7.6
    (RUSTSEC-2026-0386/0385/0387), with the lock re-pinned for tokio, a money dependency.
  - #7 (`85b3782`): str0m 0.24.1; the desktop workspace's lock file brought up to the main workspace's fixes;
    the lock re-pinned (the money closure is back to the thirty-first round's pins, but for
    tokio). RUSTSEC-2026-0387 is ignored for crypto-bigint **0.5.5** only, with a revisit date
    (2026-12-31): no release of str0m or dimpl leaves elliptic-curve 0.13 yet, and the path is
    WebRTC's DTLS, not a money crate.
- **The publish gate** (`prepublish.sh`, not published) fails on sixteen commits already
  published on 2026-10-21 and 2026-10-22: their dates carry `-0600`, and the three merge commits
  GitHub made for #2 to #4 are authored with another address. Published history is not
  rewritten, so the gate needs a baseline after them.

## Where things stand

**Phases A0, A1 and A2 are complete** (ADR 0008 §5). Every A2 piece, the Rust M1 data
plane, is built and tested: `nfx-media`, `nfx-node` (iroh, Nostr,
the pull-through origin, the scoped relay), `nutflixd` and the test player. **The Phase A exit
run passed on 2026-09-24** between host-b and laptop, over a real iroh relay and over a
direct path, played in a real browser ([`phase-a-exit.md`](phase-a-exit.md)).
**Phase A is complete.**

- **`nfx-media` (A2, 2026-09-23):**
  - the demo's L8 planning (probe, ladder, argv, storyboard) ported to Rust, with
    L8's own unit expectations ported alongside (20 cases);
  - an ISO-BMFF reader that takes CODECS from `avcC`/`esds` (5 cases, including every
    truncation of a valid init);
  - a packager and the `nutflix-package` CLI: CMAF tail, content addressing, and a
    self-check with `nfx-proto` before returning. The input is pinned to ffmpeg's
    `file:` protocol, and segment names from ffmpeg's playlist are validated.
  - Its output verifies with `nfx-verify-store` and plays, seeks and switches in
    Chromium, Firefox and WebKit. The real-ffmpeg test passes on both the system
    ffmpeg 6.1.1 and the pinned n8.1.2.
  - Finding: x264's fastest presets signal Constrained Baseline even when High is
    requested. NFX-05 §1 now says "High or a subset", with CODECS read from the stream.
- **`nfx-node` layer 1 (A2, 2026-09-23):**
  - a swappable `ContentStore` (NFX `FsStore`, sha256-named, verified on every read and
    write);
  - `Node`: an iroh endpoint with iroh-blobs as transport only. Store files are
    imported by reference, and per-rendition collections take their membership from
    each rendition's playlist.
  - `fetch` re-anchors every member to sha256 by position; a lying peer is
    `NodeError::Poisoned` and nothing it sent is stored;
  - signed gossip presence (`nfx/gossip/1`).
  - Integration test (3/3 runs, ~7 s): a self-hosted relay and a relay-only fetcher.
    The lying seeder is caught at `720p member 2`, and the gossip envelope carrying real
    tickets verifies.
  - Spec: NFX-06 §2's `meta` collection now also carries thumb and subtitle files,
    which otherwise rode no iroh collection.
  - `cargo deny` with iroh's tree: CDLA-Permissive-2.0 and Unlicense are allowed; MPL-2.0
    is excepted for `attohttpc` only; two "unmaintained" proc-macro notices
    (`paste`, `proc-macro-error`) are ignored by ID with reasons.
- **`nfx-node` layer 2, manifests and beacons over Nostr (A2, 2026-09-23):**
  - `nfx-proto` gained the publisher side: `Manifest::tags()` and `beacon::tags()`.
    Both reproduce the vectors' tags exactly, so a vector re-signs byte for byte.
  - `nfx-node::nostr` on nostr-sdk 0.45:
    - signing goes through any nostr-sdk async signer (a local key now, NIP-46 later),
      and every event is parsed back through `nfx-proto` before it is sent;
    - `Relays::manifests` returns the current revision per address (NIP-01), dropping
      whatever fails NFX-02 or falls outside the query, whichever relay sent it;
    - `watch_beacons` keeps a live table: newest per (seeder, manifest), expired
      entries pruned, capped at 4096 with the soonest-to-expire evicted;
    - `announce` publishes with TTL 60 (`BEACON_TTL`; 120 until #119), republished every
      30 s.
  - Integration test against nostr-sdk's in-process relay (4/4 runs, ~0.5 s): a
    revision replaces its predecessor, a creator-signed manifest with no `root` is
    dropped, an older beacon is skipped, and a newer one is delivered.
  - `cargo deny`: CC0-1.0 is allowed (rust-bitcoin via nostr, and CDK later).
- **`nfx-node` layer 3, the NFX-05 §6 origin (A2, 2026-09-23):**
  - `Origin` serves the §6 routes over the content store on hyper (HTTP/1.1; TLS
    belongs to the CDN or proxy in front):
    - hits carry `immutable`, and every error carries `no-store`;
    - every response carries CORS `*`, `nosniff`, and a sandboxing CSP;
    - thumb MIME types come from an allow-list, so a creator cannot make the origin
      serve HTML.
  - It serves only files listed in hash lists it verified against a manifest's `root`
    (not an open proxy), and every body is re-verified on read.
  - Pull-through (§6.2):
    - `SwarmPull` fetches misses over iroh from tickets in verified beacons, which
      lapse when their beacon expires;
    - a seeder caught lying is forgotten;
    - concurrent misses on one video share one pull;
    - a failed pull is a generic 502 `no-store`.
  - Tests (3/3 runs, ~7 s):
    - routes, headers and refusals, including a store file that rotted on disk
      (500, never served) and a `text/html` thumb (served as octet-stream);
    - pull-through over a relay-only node: the lying seeder is tried first, caught
      and forgotten, and four concurrent misses are served verified bytes over real
      HTTP.
- **`nfx-node` layer 4, the NFX-04 scoped relay (A2, 2026-09-23):**
  - `ScopedRelay` is nostr-sdk's relay behind hyper:
    - WebSocket upgrades go to the relay, and `Accept: application/nostr+json` gets the
      §3 NIP-11 document (`nfx.networks`, kinds, roles, `stun_port` when set; NIPs 1, 11,
      40 and 50).
    - §1 admission runs full `nfx-proto` verification. Anything else is `blocked: out of
      scope`, including a foreign `n`; kinds 25050, 33478 and 20465 are admitted only with
      `--embed-relay-mesh`, `--embed-relay-stun-ads` and `--embed-relay-lookup`.
    - §2 limits: one beacon per (pubkey, `a`) per 20 s; 12 manifests per pubkey per
      hour; 20 subscriptions per connection; 256 values per filter tag list; 64 KiB
      and 16 KiB size caps.
    - Beacons are forwarded, never stored; stored events are capped at 20,000.
  - The test checks each refusal's reason prefix, not just that it failed.
- **`nutflixd`, the headless node (A2, 2026-09-23):**
  - `nutflixd key new|show` writes a 0600 key file (never overwrites; refuses a key readable
    by group or others) and prints only public keys.
  - `nutflixd publish` turns a `nutflix-package` output into an open, free manifest: duration
    summed from the playlist, and the thumb with its MIME.
  - `nutflixd run`:
    - `--seed`, `--fetch` and `--pull` take manifest `a` tags;
    - `--origin` serves the pull-through origin, with `--https-url` announcing it as an
      `https` endpoint;
    - `--embed-relay` runs the scoped relay, which the host uses through the same door.
  - A fetched video is seeded afterwards, since a free M1 peer gives back what it
    watched.
  - End-to-end test (3/3 runs, ~9 s): a fetcher with an origin and an embedded relay,
    and a seeder that knows only that relay. The fetcher learns the seeder from a
    verified beacon, fetches over iroh, serves the video over HTTP and becomes a
    second seeder.
- **The test player, `web/player/` (A2, 2026-09-23):**
  - hls.js behind a loader wrapper that fetches every playlist, init and segment as
    bytes and checks its sha256 (WebCrypto) before hls.js sees it:
    - the hash list must hash to `root`;
    - every URL must be a content name listed there, or the master convenience URL;
    - there is no `onProgress`, so no partial unverified data reaches hls.js;
    - a mismatch is a load error, never data.
  - Verification is `nfx-proto` itself, compiled to WASM (`crates/nfx-wasm`), so it needs
    no WebCrypto and works from an insecure context. With `&video=<d>&segs=<n>` the hash
    list is also bound to the manifest.
  - `npm run e2e`, run in `web/player/` (PASS on every run, loopback only):
    - an ffmpeg clip goes through `nutflix-package`, then `nutflixd key new`, `nutflixd run` (seed,
      embedded relay, origin) and `nutflixd publish`;
    - headless Chromium in a fresh context plays it with every file verified, 0
      rejected, past 2 s. Since #76 the clip is one 720p rendition (it was 360p and 720p
      levels, 7 files verified); held renditions, a hostile beacon and 4K are separate
      videos of the suite;
    - from an insecure context (`http://player.test`, mapped to loopback; no
      `crypto.subtle`), it plays with 7 files verified by WASM;
    - against a lying proxy that flips a byte in every segment, the player rejects
      them and never plays.
- **Pre-push audit of all A2 work (2026-09-23), in
  [`reviews/2026-09-23-a2-pre-push.md`](reviews/2026-09-23-a2-pre-push.md):**
  - Method: `differential-review`, with an independent adversarial reviewer, plus
    `sharp-edges`.
  - 3 HIGH, 4 MEDIUM and 5 LOW findings, 3 plausible ones and 3 sharp edges, all fixed
    with tests:
    - fetching is bounded by the hash list;
    - stalling seeders go on cooldown;
    - the origin and relay cap connections;
    - the relay refuses far-future events;
    - the origin refuses query strings;
    - ffmpeg inputs are limited to local files and known video demuxers;
    - every playlist `URI` attribute is checked.
  - Spec amendments: NFX-02 §4, NFX-04 §2, NFX-05 §3 and NFX-06 §2, and one new vector
    (`duplicate-uri-attribute`).
- **CI after A2 (2026-09-23):** the first pipeline to build iroh and nostr-sdk
  on the shared runner, stalled for 30 min linking ~15 debug test binaries of ~450 MB each,
  so it was cancelled. CI now builds without debug info and with 2 jobs (sovtech's
  choice), about 94 MB per binary, and still runs every test.
- **The desktop viewer, `crates/desktop` (M1, 2026-09-24):**
  - A Tauri 2 window around `nutflixd`'s `Daemon`, which gained an internal origin with no
    listener and a runtime `watch`.
  - `watch` works like a viewer: it resolves the manifest, learns seeders from verified
    beacons and holds the video on the origin.
  - The page plays through `nfx://` while misses are pulled over iroh and re-hashed; the
    app then fetches the whole video and seeds it.
  - The key is created at first run (mode 0600, never printed). The CSP allows only the
    app's own scripts.
  - Its own Cargo workspace (like spike S2), outside `ci.yml` (only `nightly.yml` reads
    its lock, for advisories): clippy is clean, and
    `cargo deny` passes with a desktop policy (MPL-2.0 per crate for Servo's CSS
    parsers, `unic-*` unmaintained notices ignored by ID).
  - `crates/desktop/e2e.sh` (PASS) runs in a private headless GNOME Shell:
    - it packages a clip and starts a `nutflixd` seeder with an embedded relay;
    - the app watches before the manifest exists;
    - once the manifest is published, the app plays it past 3 s and ends up seeding the
      video (one rendition since #76; it was 360p and 720p).
  - **Since 2026-11-26 it keeps and seeds what its user watches, on by default** (decision
    record 0110, NFX-18; it replaces the opt-in of L4 below). A video played for a minute is
    fetched whole and seeded, and seeded again after a restart (`kept.json`); one left
    before the minute keeps nothing. Kept videos share a disk cap (20 GiB by default), the
    least recently watched making room. A one-time notice says that this computer's public
    IP address and the list of what it seeds are public, and the switch stops all
    announcing at once, leaving the files. `public_addrs_only` is always on and the
    portmapper always off, sharing or not, and every fetch dials from a second iroh
    endpoint with a fresh key that serves nothing, so the id its beacons name is never the
    one it watches with (NFX-18 §4, nfx-node `fetch_apart`). A local history shows each video's state, and
    removing one deletes this computer's copy (`crates/desktop/README.md`).
- **M1 hardening (2026-09-24,
  [`reviews/2026-09-24-hardening.md`](reviews/2026-09-24-hardening.md)):**
  - **Independent audit, then fixes (2026-09-24,
    [`reviews/2026-09-24-independent-audit.md`](reviews/2026-09-24-independent-audit.md)).**
    A fresh agent found 1 High, 4 Medium and 4 Low findings in the desktop and hardening
    commits. All are fixed except L4 below; the fixes and their tests are in the audit
    record. **Gossip is now opt-in (`--gossip`)**, because iroh-gossip lets any swarm
    member steer the endpoint (a blind SSRF).
    - **L4 (desktop privacy), decided by sovtech: seeding is opt-in.** The desktop app
      has a "Share videos I watch" setting, off by default. Without it, a watched video
      is only served to the window and never announced, and the portmapper is off
      (`Config::seed_watched`, `Config::no_portmapper`). The desktop e2e runs both
      ways.
      **Amended 2026-11-26 by sovtech (decision record 0110, NFX-18):** an app that keeps and
      seeds what its user watches or downloads may do so by default, behind a notice (its IP
      address and the list of what it seeds are public) and one switch that stops all
      announcing. L4's protections stay as rules: no private address announced
      (`NodeConfig::public_addrs_only`), no port mapping because of keeping, beacons never
      under the user's identity key. The desktop viewer's default changes in its own PR.
  - **Gossip in `nutflixd` (NFX-06 §4), opt-in.** With `--gossip`, every seeded or watched
    video joins its swarm.
    Seeders announce a signed `here` every 60 s and a `bye` on deletion, and every node
    learns seeders from verified `here`s.
    - Bootstrap uses full endpoint addresses, from relay-heard beacon tickets and
      `--gossip-peer ID@ADDR` (printed by `nutflixd run --gossip`), filtered like
      `Node::dial`.
    - **A relay-only node never gossips.** iroh-gossip feeds members' advertised
      addresses to the endpoint unfiltered, and iroh dials any relay URL, so a member
      could otherwise learn the node's IP.
    - Gossip-heard sources rank below relay beacons: evicted first, never displacing
      one. A swarm member can announce under unlimited fresh keys.
    - Test: a viewer learns a seeder that speaks only to a relay the viewer never
      sees.
  - **Creator allow-list** for scoped relays (`--allow-creator`, needs
    `--embed-relay`). Only the listed creators' manifests and deletions, and beacons
    for their videos, are admitted.
  - **`Verified<T>`** (closes S4 of the A2 audit). Every `nfx-proto` verifier returns
    it, and `Origin::hold` and `SwarmPull::learn` require it. The tests now sign real
    events.
  - **NIP-42 is blocked** on nostr-sdk. Its `LocalRelay` matches AUTH against
    `ws://<bind address>`, which never matches behind our front or a TLS proxy. It
    stays a conformant SHOULD omission; the allow-list covers the practical need.
- **The browser resolves videos by manifest address (2026-09-24):**
  - `?a=<address>&relay=<ws(s)>` makes the player query the relays for the manifest
    (NFX-04 §5 filter).
  - The current revision is picked by nfx-proto in WASM, with the NFX-02 §4 rules and
    the 15-minute future horizon; it supplies `root`, `video` and `segs`.
  - Beacons for that address are then watched (NFX-03 §5). Each verified `https`
    endpoint is an origin candidate, with an optional `&origin=` hint.
  - Origins are hints only: every byte is still checked against the signed anchor.
  - Beacon-named origins are reduced to `https://host[/prefix]` (no query, fragment or
    credentials) and capped at 32, 4 per beacon (8 until #119), so a hostile beacon cannot
    steer viewers' requests to arbitrary URLs.
  - `nfx-wasm` gained `parseATag` and the manifest `id`. Its master-playlist check now
    also accepts an origin under a path prefix, like NFX-03's
    `https://seed.example/nfx`, which previously failed every check.
  - The player e2e adds three runs, all PASS:
    - by address with an origin hint;
    - by address alone, with the origin found through a verified beacon's `https`
      endpoint (a self-signed TLS proxy in front of nutflixd, `--https-url`);
    - an address nobody published, which fails with "no valid manifest".
  - `npm run unit` (in `web/player/`) began as the origin sanitiser's 8 cases and now
    checks the library's pure parts (the header of `unit.ts` lists them).
- **`nfx-wasm`, `nfx-proto` for browsers (2026-09-23):**
  - It exports `verifyManifest`, `verifyBeacon`, `sha256Hex` and `VerifiedHashList`
    (constructed from a manifest's `video` and `segs`, or `fromRoot`, with `check` and
    `expected` per request path, and the playlist content-name rule).
  - JS numbers must be safe integers, and structured results are JSON.
  - The logic is tested natively. The bindings run under Node in `check.sh`
    (`wasm-pack test --node nfx-wasm`), so CI covers them.
  - `npm run typecheck` (in `web/player/`) is strict and clean, and runs in CI on pull
    requests that touch `web/player/` (`nfx-nat-browsers.yml`, with the NAT cells).
    `npm run unit` and the loopback e2e suites run in no workflow: the suites need
    Chromium, ffmpeg and a cargo build.

- **Repository:** the public repository (its clone line is in `README.md`); it was a private GitLab
  project when this was written. Every push
  was a fast-forward of `main` with sovtech's OK. The demo history, the spec commit
  `2e25df1` and a merge of demo `main` `6cd8765` are all in `main`.
- **ADR numbering** is coordinated with the demo session. 0006 and 0008 are this
  repository's; the demo recorded both in its own `docs/status.md` and uses 0009 onward.
- **A1 spikes: all four PASS.** One page each in [`spikes/`](spikes/):
  - **S1 iroh:** 7/7 on 4 runs, including a relay-down control.
  - **S2 Tauri:** plays, seeks and switches renditions over `nfx://` on WebKitGTK,
    3/3 runs. Linux needs gst-libav (or plugins-bad's `openh264dec`) for H.264.
  - **S3 web mesh:** 4/4 on 3 runs. P2P bytes flow through our own tracker, and a
    tampered segment is rejected.
  - **S4 CMAF:** the demo's L8 ladder works with only the container tail swapped. It
    plays in Chromium, Firefox and WebKit, and it was re-run on the demo's pinned
    ffmpeg n8.1.2.
- **Spec decisions:** sovtech accepted every recommendation after A1: 2a/2b and
  3.1–3.5, then the encryption binding. They are recorded in the ADR 0008 addendum.
  **No open spec issues remain.**
- **Housekeeping (2026-09-23):**
  - the S4 preview server is stopped;
  - the merged branches `a0/setup`, `a1/s1-iroh` and `spec/decisions-2026-09-23` are
    deleted;
  - GitLab CI was enabled then, with config path `crates/ci/gitlab-ci.yml`, on that instance's shared
    runner, with prebuilt, sha256-pinned `cargo-deny` and `wasm-pack` so that nothing was compiled on
    the runner (sovtech's choice). It runs nothing now: CI is GitHub Actions
    (`.github/workflows/ci.yml`, since `c07be45`), which pins the same two tools by sha256, and
    `crates/ci/gitlab-ci.yml` is its dormant twin.

## Done in A0

1. **Repository.** a local clone was cloned with `--no-local` from
   `spec/nfx-suite-m0` (its spec commit `2e25df1` is in `main`). Remotes at A0:
   `origin` = the private GitLab project; `demo` = the private demo repository,
   fetch-only, tracking `main` only. Demo `main` is merged, so the
   mirror is current as of `6cd8765`.
2. **The repository's working notes (not published)** and this file. Both state the read-only mirror rule and that
   the demo handoff is not the resume point.
3. **CI.**
   - `crates/ci/check.sh` runs every check: vectors, add-only, fmt, clippy
     `-D warnings`, test, deny, and wasm.
   - `crates/ci/gitlab-ci.yml` is dormant: CI runs on GitHub Actions from `.github/workflows/ci.yml`,
     and the file's own header says so.
4. **ADR 0008** (`docs/decisions/0008-multi-network-master-plan.md`).
   - ADR 0006 is amended: the demo is described in the present tense, plus a token note.
5. **Spec amendments 1–9** from the plan, plus the implementation-driven fixes listed
   in ADR 0008 §6. Highlights:
   - the wire token is `nfx` and NFX-01 is re-frozen at M0;
   - licensed chunk proofs are P2PK-locked to the mint's `redeem_pubkey`;
   - a mint-side **carry** closes a second split bypass (per-proof redemption zeroed
     the creator; see the carry rule in NFX-09 §2);
   - `key_price` accrues to `cashu_key`;
   - NFX-10 gets the paid-mesh text, and NFX-12 is new;
   - NFX-05 §6 adds caching, the pull-through origin and the new
     `/<root>/<sha256>.<ext>` path;
   - NFX-04 §7 allows an embedded relay;
   - NFX-11 pins iroh 1.x and adds `canon` §9.
6. **Test vectors.** 11 files, all regenerated by `generate.py`:
   - valid: manifest, open manifest, beacon (all 4 endpoint types), hash list;
   - invalid corpora: 33 manifests, 11 beacons, 9 hash lists, 2 playlists;
   - canon: 14 cases;
   - voucher, gossip envelope, derived identifiers.
7. **`nfx-proto`** (`crates/nfx-proto`).
   - Covers namespaces, the `n` tag, kind-38504 parse/verify, beacons, hash lists and
     playlists, canon JSON, vouchers, gossip envelopes, and the topics and infohash.
   - It reproduces every signed vector **byte for byte**: event ids and signatures,
     beacon content, hash-list bytes to root, canon texts, digests and signatures.
     Every invalid case is rejected for its stated reason.
   - 12 test groups pass **natively and on `wasm32`** under Node (`wasm-pack test --node`).

## Verification (2026-09-23, on laptop)

| Check | Result |
|---|---|
| `generate.py --verify` | 11/11 OK |
| `cargo test --workspace` | 12/12 |
| `wasm-pack test --node nfx-proto` | 12/12 |
| `cargo clippy --workspace --all-targets -- -D warnings` | clean |
| `cargo fmt --check` | clean |
| `cargo deny check` | advisories, bans, licenses, sources ok |
| `git diff demo/main...HEAD -- packages docs/plan docs/lanes docs/handoff docs/status.md scripts` | empty |
| JSON schemas vs vectors (jsonschema, one-off) | valid vectors pass; the schema-level invalid cases fail |
| carry rule (Python property test, 20 000 random runs, one-off) | creator gets exactly `floor(T·c/10000)`; seeders ≥ exact share |

## Next

1. **A2 — the Rust M1 data plane**, per ADR 0008 §5:
   - ~~`nfx-media`~~ done;
   - `nfx-node`: ~~store trait, iroh seed/fetch, gossip, Nostr manifests and
     beacons, the pull-through origin~~ done; the per-member window gate comes with
     M2;
   - ~~`nutflixd`~~ done, with gossip since 2026-09-24;
   - ~~a scoped relay~~ done (`nfx-node::relay`, for `nutflixd` to embed or run alone);
   - ~~a test player page~~ done (`web/player/`);
   - ~~the desktop viewer~~ done (`crates/desktop/`, Tauri 2, `crates/desktop/e2e.sh`);
   - ~~**the Phase A exit run: multi-host**~~ PASS 2026-09-24, host-b ↔ laptop
     ([`phase-a-exit.md`](phase-a-exit.md)).
2. ~~**`nfx-proto` WASM bindings**~~ done (`crates/nfx-wasm`; the test player uses
   them). ~~Resolving a manifest by `a` tag over Nostr in the browser~~ done
   (2026-09-24): see below.
3. ~~**M1 spec freeze**~~ **done 2026-09-24, undone 2026-11-27:** NFX-02 to 06 were Frozen (M1)
   ([`freeze-m1-candidate.md`](freeze-m1-candidate.md)). While they were, a behaviour change
   needed a `specver` bump, with three recorded exceptions: NFX-04 was amended in place on
   2026-11-18, 2026-11-19 and 2026-11-24 (additive MAYs; its changelog says why). Since
   2026-11-27 no document is frozen before 0.10.0 (`spec/README.md`).
   - Real iroh tickets are pinned byte for byte, schemas are checked in CI, and the gossip
     size limit is enforced.
   - Deletion is decided (targeted NIP-09 deletions admitted) and implemented end to end.
   - Freezing is sovtech's call.
4. Carried risk: the iroh-blobs 0.103 README still says "not production quality". The
   containment plan is in the S1 page.
5. ~~Add the schema check (`jsonschema`) to `check.sh`~~ done (`spec/schemas/check.py`).
6. ~~M1 hardening carry-forwards~~ done 2026-09-24: gossip in `nutflixd`, the creator
   allow-list and `Verified<T>`. NIP-42 is blocked upstream (see above).
7. ~~The WebRTC browser mesh (NFX-10)~~ **built 2026-09-24**
   ([`nfx-10-m1-plan.md`](nfx-10-m1-plan.md)).
   - The independent audit found no High issue and no unverified-bytes path. Its 5
     Medium and 5 Low findings are fixed
     ([`reviews/2026-09-24-nfx10-independent-audit.md`](reviews/2026-09-24-nfx10-independent-audit.md)).
   - sovtech approved the push.
   - A tracker behind a same-host TLS proxy needs that proxy to set
     `X-Forwarded-For`.
   - The player joins with `&tracker=`, and every segment from a peer or HTTP is
     verified by WASM.
   - `nutflixd --embed-tracker` admits only the swarms of videos it holds.
   - `nutflixd --bridge` is a Rust WebRTC peer (str0m) that serves browsers from the
     verified store.
   - `e2e-mesh.ts` passes 3/3. NFX-10 stays Draft (freeze at M4).

8. ~~**The M1 exit run**~~ **PASS 2026-09-24**, host-b ↔ laptop
   ([`m1-exit.md`](m1-exit.md)).
   - A creator published, and host-b seeded with its relay, origin, tracker and bridge.
   - The desktop app played over iroh with sharing off (served only) and on (seeded).
   - A browser resolved the video by address and played on over WebRTC from host-b's
     bridge after its origin was cut.
   - **M1, the free end-to-end slice, is complete.**
9. **Next: M2, paid delivery (open mode) on every transport** (ADR 0008 §5). This is
   money code: ADR 0008's `nfx-wallet` (built as `nfx-pay`, with its wallet, and
   `nfx-pay-wire`), pay/1 (NFX-07), the mint extension (NFX-09) and the web wallet. It
   gets the locked-directory rule and its own security stage (ADR 0008 §4).
   Plan and decisions: [`m2-plan.md`](m2-plan.md). sovtech chose the demo's staging, and a
   persistent testnet mint.
   - **M2.0 is built and reworked thirty-one times**, on branch `m2/audit-loop` (begun on
     `m2/contracts`, which stops at the twenty-ninth record's draft), merged to `main`
     through the thirty-first audit (`406df45`, `0b69f8a`). The branches `m2/r32` to
     `m2/r35` build on it and are not merged to `main`. (Until the thirty-first audit
     this line named `m2/contracts` and said "not yet pushed"; until 2026-11-26 it said
     "pushed and not yet merged".) It holds the pay/1 wire and vectors, the session
     contracts,
     the mock, and the adversary suite. Thirty-one independent audits found 19, 30, 28,
     20, 19, 22, 23, 8, 12, 17, 9, 7, 8, 8, 9, 7, 10, 8, 8, 7, 7, 9, 23, 22, 22, 20, 15,
     23, 26, 26 and 33 gaps (the thirtieth's are its confirmed findings: two more were
     refuted; all 33 of the thirty-first's were confirmed, one of them, another's again,
     through that other's verdict); the
     resolutions are recorded in each audit's file, and the next audit checks them
     ([first](reviews/2026-09-24-m2.0-independent-audit.md),
     [second](reviews/2026-09-24-m2.0-second-audit.md),
     [third](reviews/2026-09-24-m2.0-third-audit.md),
     [fourth](reviews/2026-09-24-m2.0-fourth-audit.md),
     [fifth](reviews/2026-09-24-m2.0-fifth-audit.md),
     [sixth](reviews/2026-09-24-m2.0-sixth-audit.md),
     [seventh](reviews/2026-09-24-m2.0-seventh-audit.md),
     [eighth](reviews/2026-09-24-m2.0-eighth-audit.md),
     [ninth](reviews/2026-09-24-m2.0-ninth-audit.md),
     [tenth](reviews/2026-09-24-m2.0-tenth-audit.md),
     [eleventh](reviews/2026-09-24-m2.0-eleventh-audit.md),
     [twelfth](reviews/2026-09-24-m2.0-twelfth-audit.md),
     [thirteenth](reviews/2026-09-24-m2.0-thirteenth-audit.md),
     [fourteenth](reviews/2026-09-24-m2.0-fourteenth-audit.md),
     [fifteenth](reviews/2026-09-24-m2.0-fifteenth-audit.md),
     [sixteenth](reviews/2026-09-24-m2.0-sixteenth-audit.md),
     [seventeenth](reviews/2026-09-24-m2.0-seventeenth-audit.md),
     [eighteenth](reviews/2026-09-24-m2.0-eighteenth-audit.md),
     [nineteenth](reviews/2026-09-24-m2.0-nineteenth-audit.md),
     [twentieth](reviews/2026-09-24-m2.0-twentieth-audit.md),
     [twenty-first](reviews/2026-09-24-m2.0-twenty-first-audit.md),
     [twenty-second](reviews/2026-09-24-m2.0-twenty-second-audit.md),
     [twenty-third](reviews/2026-09-24-m2.0-twenty-third-audit.md), the first run as four
     parallel lenses with each finding verified by a skeptic,
     [twenty-fourth](reviews/2026-09-24-m2.0-twenty-fourth-audit.md),
     [twenty-fifth](reviews/2026-09-24-m2.0-twenty-fifth-audit.md),
     [twenty-sixth](reviews/2026-09-24-m2.0-twenty-sixth-audit.md),
     [twenty-seventh](reviews/2026-09-24-m2.0-twenty-seventh-audit.md),
     [twenty-eighth](reviews/2026-09-24-m2.0-twenty-eighth-audit.md),
     [twenty-ninth](reviews/2026-09-24-m2.0-twenty-ninth-audit.md),
     [thirtieth](reviews/2026-09-24-m2.0-thirtieth-audit.md),
     [thirty-first](reviews/2026-09-24-m2.0-thirty-first-audit.md)). **sovtech's bar for the push
     is zero findings** (re-confirmed after the sixth). The lock's guarantee is now
     stated in `crates/ci/check-locked.sh`: the money crates' files and build inputs, and
     every target of theirs, failing closed; other crates are out of scope. With sovtech's OK, the minimum role for GitLab pipeline variables on
     the private GitLab project is *no one* since 2026-09-24 (fifth audit, #13).
     - A refused watcher pays ahead, so free identities cannot lock out paying ones.
     - A lying seeder gets at most one payment per seeder identity the watcher pays.
     - An unsettled payment survives a dropped connection.
     - **NFX-07 changed shape.**
       - The seeder swaps before it acks.
       - Bans and the global cap are seeder-wide, windows are per account, and the global
         cap is a rate (`debt_ttl`).
       - `quote` carries the account's position, so a watcher can resume.
       - HTTPS origins take one payment per request.
     - The suite has 149 scenarios (101 until the thirty-first audit: eight tables of the
       watcher over one shared list of its inputs, 39 seeder scenarios run again at a
       second quoted mint, and one in which a seeder's two mints hold its swaps at once),
       run on four harnesses (the mint answering at once;
       its reads as round trips; every call an entry or a sweep awaits answered by a
       wake from another thread; every quoted mint's keyset listing asked for at the
       engine's start) and under 22 honest timings (answers late, out of order or woken
       for nothing; outcomes and sweeps settled on tasks of the engine's own; more polls
       at every step; entries, their answers and their wakes through tasks of the
       engine's runtime; a closed connection or the clock taken on such a task; keys and
       listings held from the start), and the longest scenario once more with every
       answer 10 ms late. Each runs on its own thread under a real-time limit of 300 s,
       which ends a hang. The limit is sized for a machine under load and for a mint that
       answers in milliseconds: a slower mint it does time, so the contract has a
       harness's mint answer within about ten milliseconds (the thirtieth audit; until
       then this said the limit times nothing). The suite judges progress by
       the answers an engine awaits and by its settling, never by one poll or one turn:
       an engine has settled after 100 turns of the runtime with no answer under way,
       and an entry on a thread of its own waits once it has stood idle through 100 such
       turns or been polled 100 times more. It never blocks its runtime's thread. 1,495
       planted defects (942 of the seeder, 553 of the watcher) are registered in 3,599
       entries, each entry one defect on one harness against one scenario, and each to
       fail an assertion of the suite (a hang, a panic raised elsewhere, or a runtime
       panic of Rust's own, is not a catch); 239 of the entries are of a defect that acts
       only at a seeder's quoted mints other than the first. The timings' file holds 3,279
       tests. On `c60f864`, the thirty-first audit's tree before its last five commits,
       each of the 3,599 entries fails a check of the suite, and the honest mock passes
       all 149 scenarios on the four harnesses and all 3,279 tests under the timings; what
       ran on the final code tree, `1030738`, is in that audit's record, with what had not
       yet run when it was written, the lock's re-pin among it. Before that round the figures were 101
       scenarios, 1,415 defects (915 and 500), 3,122 entries and 2,223 tests: on `a2e0ecc`, the tree with the thirtieth
       audit's resolutions and those of the review before the push, each of the 3,122
       does, and the honest mock passes all 101 scenarios on the four harnesses and all
       2,223 tests under the timings. On that tree one of the 2,223 tests failed once, at `opt-level` 1, and passed
       when its part was run again: the suite could take an engine to have settled with
       tasks of the runtime still unrun, and `a22fdf5`, the final code tree, ends a turn
       of the suite's waiting only once every task ready as it began has run. On
       `a22fdf5` each of nfx-pay's eight test binaries passed twice without optimisation,
       the second time in the lock's re-pin; nfx-pay-wire's two and the two crates'
       doctests, unchanged in the round, ran there once, in the re-pin (the runs are in
       the thirtieth audit's record; until the thirty-first audit this said "every binary
       passed twice").
     - A swap with no answer is decided by reading its inputs (NUT-07), then its outputs
       (NUT-09), outside the engine's lock: unsigned outputs are nothing only once an
       input is spent (a `PENDING` input is not), so a request the mint holds before
       reserving its inputs cannot stall an honest pair past the watcher's reclaim. One
       the mint has reserved waits for the mint to finish or roll it back. An account's
       own `hello` and `pay` read its own; a background sweep reads the rest, split
       within the mint's request limits; one still unspent after `account_ttl` is
       completed, a retry settled by its answer, so it is credited, not lost, and ends
       even if the mint refuses it for good.
     - The pay/1 wire is its own crate, `nfx-pay-wire` (re-exported by nfx-proto).
     - The lock pins both money crates whole, nfx-pay and nfx-pay-wire, and their
       dependency closure, and refuses build-environment tricks. After the build it
       verifies what every target of theirs compiled (failing closed on a target without
       dep-info), and that the money tests all ran (every test target cargo lists for the
       two crates, each reporting the number of tests pinned for it), building in a
       directory made for the run; the CI job refuses a checkout holding untracked or
       ignored paths, so a restored cache cannot stand in for the build. Its guard skips
       the lock only on a branch that holds no money code and never held any, judged by
       its history and by the names cargo reads. Code in other crates is out of its
       scope, as the check itself states.
   - **Next:**
     - the twenty-ninth independent audit (2026-09-29) reported 26 findings, each
       resolved for its whole class, not the one instance found: as tables of cases
       where the suite runs the class, and in spec and CI text for the rest. All are
       resolved on `m2/audit-loop`, where group d (how the suite waits, 20 to 22) was
       finished on the merge of groups a, b and c. An independent review of group d and
       a completeness review of every class table then found 9 issues (2 Medium, of the
       suite and not of a money bound) and 47 gaps (Low or Info). They are resolved in
       four groups, brought together on one tree: the seeder's class tables and the
       watcher's, enlarged (32 gaps, one of them closed in spec text alone); origins,
       the lock and CI, in the specs, the CI workflow, one locked stub's doc and the
       lock's scripts, with no defect planted (12 gaps and one issue); and how the suite
       waits, by changing the suite, its contract and its runner (the other 8 issues,
       both Medium ones among them, and 3 gaps). A review of that tree, which ran
       nothing, then confirmed 31 issues more, of the suite's code, the registry and
       what the tree's docs, the specs and these documents said; they are corrected on
       it, by reading, and were run afterwards. A security-focused review before the
       push then confirmed four findings, none above Low. For the three that concern the
       tree, the lock's listings fail closed, a run under a replaced panic hook is never
       finished, and a panic that an entry's thread kept reaches the scenario's thread
       where the suite looks. 66 scenarios became 101, 11 honest timings 22, and 2,092
       planted entries 2,906 (1,084 planted defects became 1,343). On the final code
       tree, `9cb71e1`, fmt, clippy and `cargo doc` are clean, every test binary of
       nfx-pay passes, and each planted entry fails a check of the suite. The lock's
       re-pin over that tree and CI's run on the re-pinned commit are in the audit's
       [record](reviews/2026-09-24-m2.0-twenty-ninth-audit.md), with what stays open;
     - the thirtieth independent audit (2026-10-11, of `a444cd2`) reported 28 findings.
       26 were confirmed (1 Medium, 15 Low and 10 Info; one of them another's again), and
       two, of the lock, were refuted and taken as hardenings all the same. No money bound
       is broken in the honest mock. The Medium was a gap of the suite: no scenario drove
       a swap's outcome at a quoted mint other than the first, so an engine that kept a
       late payment's proofs there and credited nothing passed. All but one are resolved
       on `m2/audit-loop`, in three groups (the lock, CI and the documents; the watcher;
       the seeder), with no scenario added: every case extends one of the 101, and 2,906
       planted entries became 3,122 (1,343 planted defects became 1,415). The honest mock
       changed in two places, both now NFX-07's text: no payment asks a mint for keys or
       a keyset listing at or past its deadline; and a seeder answers the `hello`, for a
       video it no longer serves, of a peer whose only record there is a swap abandoned
       in flight, from that payment's deadline. The second was decided in resolving the
       round, and sovtech may reverse it. **One confirmed finding is not fixed:** NFX-07
       §3a's half-window credit bound does not hold once a watcher has two requests
       unanswered at a time (the true bound is half the window plus the requests
       unanswered at once, less one). The decision is sovtech's, between three courses,
       and none is taken yet. A review before the push found nothing private and no check
       weakened. What it found, none above Low, is resolved: in the code by `a2e0ecc`, in
       README and CONTRIBUTING in the documents' commit; four Info items were left as they
       are, and the record names them (until the thirty-first audit this said all of it
       was resolved on `a2e0ecc`). One
       test of `honest_timings` failed once on that tree and passed when run again: the
       fault was in how the suite waits a turn, and `a22fdf5` resolves it.
       The audit's [record](reviews/2026-09-24-m2.0-thirtieth-audit.md) has the runs and
       what stays open;
     - the thirty-first independent audit (2026-10-12, of `f7b10be`) reported 33
       findings, and all 33 were confirmed (2 Medium, 15 Low and 16 Info; one of them
       is another's again and stands on that one's verdict). No money bound is broken in the honest mock, and no auditor found
       a sentence of NFX-07 that the honest mock contradicts. Both Mediums were gaps of the
       suite. The thirtieth record's "every outcome now runs at a second quoted mint" was
       not so: nine defects that act only at a second quoted mint passed, four of them
       keeping an honest payer's proofs without credit. And a watcher that pays again over
       its own unanswered payment every 60 s, without bound, passed. The thirtieth round
       had closed its findings cell by cell and the auditors planted beside the cells, so
       this round resolves by structure, on `m2/audit-loop`: one list of a watcher's
       inputs, made from the `Viewer` trait and shared by eight tables; every scenario
       whose seeders a case pays run whole at each quoted mint from one list, with a
       registered form for a defect that acts at the other mints only; unit tests that pin
       what a turn of the suite's waiting is; and a lock that refuses a file which uses
       the suite's macro without being named in it, and reads the money crates' sources as
       code. 101 scenarios became 149, and 3,122 planted entries 3,599 (1,415 planted
       defects became 1,495). Two of the three groups removed existing coverage while they
       added the new structures; a review of what was removed found it before any push,
       one requirement asserted nowhere among it (a late invalid outcome bans nobody), and
       everything removed was restored. **Not fixed, and sovtech's:** the half-window
       credit bound, as before; a fault that takes one quoted mint down while another
       answers, which needs a new method of the locked `Harness` trait; and five
       requirements this round wrote into NFX-07 or the pinned contract, each stricter
       than what stood, which sovtech has not yet decided. The suite has about half as
       many scenarios again, and what CI's check job takes on this tree, having taken 112 min 6 s of
       its 180 on the audited one, is in the audit's
       [record](reviews/2026-09-24-m2.0-thirty-first-audit.md) once it has run, with the
       runs and what stays open;
     - sovtech's decisions, taken on 2026-10-25 ([`m2-plan.md`](m2-plan.md), "Decided"):
       one unanswered request at a time for a seeder and a video, the licensed `due` before the
       next request after a refusal, and "answered" as served whole, refused or abandoned; the five requirements
       accepted; a fault that names one mint added now, to the locked `Harness` trait; reading
       A and "that much, not merely at most" kept. Making them is the thirty-second round's
       work;
     - then a thirty-second independent audit, until one reports nothing (the branches
       `m2/r32` to `m2/r35` build on `m2/audit-loop` and are not on `main`);
     - sovtech's OK to push M2.0 (given, once the audits are clean);
     - the testnet mint: sovtech approved its deployment once its runbook's checks
       are clean (a private record);
     - then M2.1, the serial security session.
10. **After NFX-07 freezes and M2.1 ships: NFX-15**, the channel rail, in M2's discipline
    (an adversary suite in both engines before any real mint; ADR 0104 §5.3). **NFX-16
    needs neither**: its reader and scorer are built (#16); publishing waits for a user
    identity in the apps.

## Not verified / known gaps

- **Lock pins before the public tips do not match.** The history was rewritten for
  publication (names and URLs in pinned files changed), and only each branch tip was
  re-pinned; an older commit's `crates/ci/locked.sha256` names the private history's files.
- **GitLab CI's first real run failed only its last step.** Vectors,
  add-only, fmt, clippy, test and deny all passed on the shared runner. The WASM tests
  crashed Node: Debian bookworm's `nodejs` 18.20.4 aborts in V8 on the wasm32 test
  binary. This was reproduced locally with official Node 18.20.4, while 22.22.0 passes.
  The fix pins the official Node 22.22.0 build (sha256 from nodejs.org `SHASUMS256.txt`).
  **The pipeline then passed every step in 95 s** on the shared runner. That was GitLab CI, on
  2026-09-24; CI now runs on GitHub Actions (`.github/workflows/ci.yml`), whose `check` job pins
  Node 22.23.4 (since 2026-11-06). The job also did a read-only fetch of the demo's `main`
  for the add-only check, which went with the mirror. `wasm-pack test` downloads its matching
  `wasm-bindgen` runner at run time, unpinned.
- **Not tested on this host:** mpv (not installed), Safari (needs macOS/iOS; WebKit
  passed as the closest proxy), macOS WKWebView and Windows WebView2 (S2 covered
  Linux only).
- **The canon rule was cross-checked Python ↔ Rust only.** The JavaScript note (sort by
  code point, not UTF-16) is still untested: the web client (`web/player/`) uses the WASM
  build and has no JavaScript canon. The WASM build is the intended single implementation
  for browsers.
- **No Rust implementation of NFX-12 exists.** The profile was rewritten as files over
  Protomux on HyperDHT (ADR 0101), and spike S5′ found that peeroxide 1.7.3, the one Rust
  HyperDHT, does not interoperate with the reference stack (`spikes/s5-hyperdht.md`). Only
  nutflix-pear speaks it, over the reference JavaScript stack.
- **The paid mesh's fork points** in p2p-media-loader v4 (NFX-10 §3.2: the upload gate
  and pay/1 framing) are mapped from the 4.0.0 source (S3) but not yet built. The free
  mesh's engine is already built from that source with a pinned patch
  (`web/player/engine/`), which holds neither.
- **k256's deterministic signing** (`PrehashSigner`, zero `aux_rand`) is used for
  vectors and tests. User keys belong in a proper signer (nostr-sdk / NIP-46) in
  `nfx-node`.
