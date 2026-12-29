# NFX-11 — Registry, schemas, test vectors, conformance

**Status: Living document** · updated at every freeze.

Single table of every shared constant, so no constant lives twice across NFX docs.

## 1. Kinds

| Kind | Range class | Document | Meaning |
|---|---|---|---|
| 38504 | addressable | NFX-02 | video manifest |
| 20464 | ephemeral | NFX-03 | availability beacon |
| 30166 | addressable | NIP-66, profiled by NFX-04 §6 | scoped-relay announcement (adds `n` tag) |
| 7368 | regular | `nostr-identity` fact op (`nostr-social-memory` `rating`), profiled by NFX-16 | seeder rating: scope `nfx.seeder`, adds `n` and `expiration` |
| 25050 | ephemeral | the NIP-DC draft's signaling kind, profiled by NFX-10 §6 | mesh signaling: `connect`, `disconnect`, `offer`, `answer` with `i` = `nfx-mesh/1`, `y` = `nfx`; readers ignore every other `i` |
| 33478 | addressable | NFX-10 §1 | STUN service announcement: `d` = the server's global unicast `ip:port`, `n` per network served (1 to 8), `expiration` at most 24 h after `created_at`; signed by the server's operator |
| 20465 | ephemeral | NFX-17 | seeder lookup: `t` = `ask` (signed by a viewer's throwaway key) or `tell` (a seeder's answer, `p` = the ask's signer, embedding its signed kind-20464 beacon) |

Provisional until submitted to `nostr-protocol/registry-of-kinds`. Both 38504/20464
chosen unclaimed as of 2026-09-16. 7368 is not ours: it is `nostr-identity`'s, also used by
nostr-vpn (scope `vpn.exit`), and NFX-16 only profiles it. 25050 is not ours either: it is the
NIP-DC draft's, which other applications use under their own `i`, and hashtree uses with
another shape; NFX-10 §6 adds only the protocol identifier `nfx-mesh/1`. 33478 is ours,
chosen unclaimed on 2026-11-19 (neither the NIPs kind table nor `registry-of-kinds` lists it):
addressable, so a relay keeps one announcement per operator key and server and a newer one
replaces the older, and NIP-40's `expiration` bounds how long one lives; its digits echo
3478, STUN's default port (RFC 8489). 20465 is ours, chosen unclaimed on 2026-11-22 (neither the
NIPs kind table nor `registry-of-kinds` listed it): ephemeral, like the beacon a tell carries,
and the kind after it.

## 2. Namespaces (NFX-01 §2)

`nfx:mainnet:1` (production) · `nfx:testnet:1` (interop testing) ·
`nfx:regtest:1` (local). Custom = `nfx:<name>:<int>`. The token is `nfx` and nothing
else; `nutflix:*` namespaces are void (NFX-01 §2).

## 3. ALPNs & topic grammar

| Wire | Value |
|---|---|
| blob transfer | iroh-blobs standard ALPN of the pinned series (§4) |
| payment channel | `nfx/pay/1` |
| gossip | `nfx/gossip/1` |
| swarm topic | `sha256("nfx/1/swarm/" + namespace + "/" + video-id)` (hex) — NFX-06 §4 |
| web stream swarm ID | `nfx/1/web/<namespace>:<video-id>/<rendition-id>` (one swarm per rendition) — NFX-10 §2 |
| web tracker infohash | `base64(sha1(stream swarm ID)[0..15])`, 20 ASCII chars (p2p-media-loader v4 `computeInfoHash`) — NFX-10 §2 |
| web mesh room secret | the first of `h_0 = sha256(utf8("nfx/1/web/room") \|\| 0x00 \|\| utf8(stream swarm ID))`, `h_(i+1) = sha256(h_i)` that is a secp256k1 secret key; the room key `P` is its x-only public key — NFX-10 §6.1 |
| web mesh signaling | kind 25050, `i` = `nfx-mesh/1`, `y` = `nfx`; room proof challenge `nip-dc-presence-v1` (NIP-DC §§2, 5) — NFX-10 §§6.2–6.3 |
| web video room ID | `nfx/1/web/video/38504:<creator key>:<namespace>:<video-id>`; its room key derived as a stream swarm's is — NFX-10 §6.9 |
| web file channel | WebRTC data channel labelled `nfx-files/1`; a type byte, then 0 `get`, 1 `data`, 2 `end`, 3 `missing` (NFX-12 §4's, byte for byte), 4 `hello`, 5 `cancel`, 6 `busy`, 7 `list`, 8 `have`, 9 `beacons` — NFX-10 §6.10 |
| HyperDHT topic (MAY) | `sha256("nfx/1/hyper/" + namespace + "/" + video-id)`, the 32-byte digest itself (vectors print it in hex) — NFX-12 §3 |
| HyperDHT `bind` message | `utf8("nfx/hyperdht/1:" + seeder + ":" + namespace)`, signed with Ed25519 by the peer key — NFX-12 §2 |
| Protomux file protocol | `nfx/files/1`, channel id `utf8(<namespace>:<video-id>)`, types 0 `get`, 1 `data`, 2 `end`, 3 `missing` — NFX-12 §4 |
| Protomux payment protocol | `nfx/pay/1`, channel id `utf8(<namespace>:<video-id>)`, type 0 one NFX-07 §2 message — NFX-12 §5 |

Beacon endpoint types (`endpoints[].t`, NFX-03 §4). Readers skip types they do not
implement:

| `t` | Document |
|---|---|
| `iroh` | NFX-06 |
| `https` | NFX-05 §6 (optional `renditions`: the renditions its origin serves, NFX-03 §4) |
| `webrtc` | NFX-10 §2 |
| `stun` | NFX-10 §1 (a STUN server for browsers' `iceServers`) |
| `hyperdht` | NFX-12 §2 (optional; optional `renditions`, as `https`'s) |
| `hyper` | deprecated: parsed, never emitted or dialed (NFX-12 §2) |

Capability keys:

| Where | Key | Document |
|---|---|---|
| relay NIP-11 document | `"nfx"` | NFX-04 §3 (optional `stun_port`: the UDP port its host answers STUN on, NFX-10 §1) |
| mint NUT-06 info | `"nfx"` (incl. `redeem_pubkey`) | NFX-09 §1 |

## 4. Pinned dependency series

| Component | Pin | Notes |
|---|---|---|
| iroh / iroh-relay | **1.x** (1.2.0 at pinning, 2026-09-23; 1.5.0 since 2026-12-20) | the iroh 1.x wire; nothing pre-1.0 is conformant |
| iroh-blobs | **0.105.x** (depends on iroh ^1; 0.103.x until 2026-12-20) | its standard ALPN (`/iroh-bytes/4`) is the NFX blob wire; tickets are its `BlobTicket` string form, whose byte layout NFX-06 §2 states and `tickets.json` pins |
| iroh-gossip | **0.103.x** (depends on iroh ^1.4; 0.101.x until 2026-12-20) | carries `nfx/gossip/1` (NFX-06 §4) |
| p2p-media-loader | **v4** (4.0.0 at pinning; upstream for the free mesh, a maintained v4 fork for the paid mesh) | NFX-10 §§1–3; its `computeInfoHash` defines the tracker infohash |
| HyperDHT stack | the wire of hyperdht 6, @hyperswarm/secret-stream 6 and protomux 3 (6.34, 6.9.1 and 3.11 at pinning, 2026-10-21) | NFX-12 §8 (optional); the pin is the wire behaviour and its fixtures, not a package version |
| Cashu protocol | NUT-00/02/03/06/07/08/11/12 | via CDK or cashu-ts; NUT-08 only for its blank outputs (NFX-09 `redeem`) |
| Media profile | NFX-05 §1 | no external pin |

The three iroh crates are one series: a bump of any of them is an NFX-11 edit only,
made together.

The 2026-12-20 bump (iroh 1.5, iroh-blobs 0.103.x → 0.105.x, iroh-gossip 0.101.x →
0.103.x) keeps the wire, by a comparison of the two series' sources
(`docs/nfx/reviews/2026-12-19-iroh-1-5-pre-push.md`):

- The ALPNs are unchanged: `/iroh-bytes/4` for blobs, `nfx/gossip/1` for gossip.
- iroh-blobs' protocol module is byte-identical between the two series, and both encode
  range specs the same way. 0.105.x adds one check on decoding: it rejects range specs that
  are not in canonical form, which 0.103.x accepts. Every request NFX builds
  (`GetRequest::blob_ranges`) is canonical, so either series reads the other's. One form
  is not: a `GetManyRequest` with no hashes is encoded non-canonically, by 0.105.x's
  encoder as by 0.103.x's, and 0.105.x rejects it. NFX sends no `GetManyRequest`.
- iroh-gossip keeps its framing and its message types. Its stream header gains a flag
  byte, and each series reads the other's header.
- The `BlobTicket` string form is unchanged: `tickets.json` decodes and re-encodes byte for
  byte under 0.105.x.

So this entry declares the previous series (iroh 1.x with iroh-blobs 0.103.x and
iroh-gossip 0.101.x) wire-compatible with the pinned one, as NFX-06 §5 allows: the ALPNs
are the same, and each series reads every request and message NFX sends from the other
(the `GetManyRequest` form above is not one of them). Nodes on it are expected to
interoperate with the pinned series, although they are no longer the pinned series. This
rests on the source comparison alone: no node of one series has yet been run against a
node of the other.

Pear's iroh helper moves to iroh 1.5.0 but keeps iroh-blobs 0.103.1 (pear #179); it uses
no iroh-gossip. Its iroh-blobs is the previous series, which the declaration above covers.

**Every network runs its own `iroh-relay`** from the pinned series (NFX-06 §1). The
public relays run by iroh's developers stop serving pre-1.0 clients on 2026-09-30.
They are a convenience whose policy is not ours, and no NFX network may depend on
them.

## 5. HTTP surfaces

| Surface | Spec |
|---|---|
| `GET <base>/<sha256>[.<ext>]` (+ HEAD), `<base>` an origin's base URL | NFX-05 §6 |
| `GET <base>/<root>`, `GET <base>/<root>/master.m3u8`, `GET <base>/<root>/<sha256>.<ext>` | NFX-05 §6 |
| `Cache-Control: public, max-age=31536000, immutable` (and its limits) | NFX-05 §6.1 |
| `X-NFX-Pay` / `X-NFX-Price` / `X-NFX-Mints` / 402 / 503 | NFX-07 §4 |
| `POST /v1/nfx/{escrow,license,redeem,claim}` | NFX-09 §2 |

## 6. Error codes (payment)

| Code | Meaning | Defined in |
|---|---|---|
| `underpaid` | pay short of chunks claimed; also license payment short | NFX-07 §3, NFX-09 §2 |
| `overpaid` | payment exceeds the exact amount: license payment above `key_price`, or a `pay` above chunks × price | NFX-09 §2, NFX-07 §3 |
| `bad-mint` | proofs from an unaccepted mint | NFX-07 §3 |
| `spent` | a proof of the token is already spent (the peer is banned) | NFX-07 §3 |
| `bad-lock` | licensed chunk proof not P2PK-locked to the mint's `redeem_pubkey`, locktime too near, or no valid DLEQ | NFX-08 §4.1, NFX-09 §2 |
| `stale` | `pay.upto_chunk` ≤ last acked watermark | NFX-07 §2 |
| `bad-token` | token unreadable, not unit `sat`, of more than one mint, with more than 64 proofs, with locked proofs (in open mode: a licensed video's are P2PK-locked, and `bad-lock` if not), with a missing or invalid DLEQ, or with proofs the mint refuses as invalid (the last is also a ban) | NFX-07 §3 |
| `banned` | the peer is banned by this seeder (a spent or invalid proof), until `ban_ttl` | NFX-07 §3 |
| `mint-unavailable` | the seeder could not complete the swap: the mint could not be reached, the seeder's own swap failed or was refused as pending, or no answer came within 60 s of the `pay`'s arrival; or it did not swap, because an earlier payment's outcome on the account is still unknown. Not a ban, and nothing credited by then (a late claim is credited later) | NFX-07 §3 |
| `bad-session` | the session id names a session that is open, or the peer holds too many open or waiting sessions | NFX-07 §3 |
| `payment-required` | license requested without payment/voucher | NFX-09 §2 |
| `bad-voucher` | voucher signature, presenter (NIP-98 ≠ `seeder`), whitelist or expiry failed | NFX-08 §5, NFX-09 §2 |
| `unknown-video` | the mint has no escrow for that manifest address `a`; or the seeder does not serve the video named in a pay/1 `hello` | NFX-09 §2, NFX-07 §2 |
| `root-mismatch` | escrow conflict: same `a` with a different `root` or `key` | NFX-09 §2 |
| `below-fee` | redemption's NUT-02 input fee ≥ its total; batch and retry | NFX-09 §2 |

New codes are non-breaking (NFX-01 §4); clients MUST tolerate unknown ones.

## 7. Schemas and test vectors

| Artifact | Path |
|---|---|
| Hash-list JSON Schema | `schemas/hashlist.schema.json` |
| Beacon content JSON Schema | `schemas/beacon-content.schema.json` |
| Manifest event vector | `test-vectors/manifest.json` |
| Beacon event vector | `test-vectors/beacon.json` |
| Hash-list blob vector, and playlists that MUST be accepted (NFX-05 §3.1) | `test-vectors/hashlist.json` |
| Open-mode manifest: an update that delists the licensed one, with a tag readers ignore (NFX-02 §6) | `test-vectors/manifest-open.json` |
| Deletion of the manifest, and events that MUST be rejected as one (NFX-02 §6) | `test-vectors/deletion.json` |
| Invalid-manifest vectors (signed; every one MUST be rejected) | `test-vectors/manifest-invalid.json` |
| Invalid-beacon vectors (signed; every one MUST be rejected) and a beacon whose only endpoint is of an unknown type (NFX-03 §4) | `test-vectors/beacon-invalid.json` |
| Hash lists, playlists and other files that MUST be rejected (NFX-05 §§2–4) | `test-vectors/hashlist-invalid.json` |
| iroh collections and tickets of the hash-list vector (NFX-06 §2) | `test-vectors/tickets.json` |
| Canonical-JSON vectors | `test-vectors/canon.json` |
| Voucher vector | `test-vectors/voucher.json` |
| Licensed-mode encryption vector (XChaCha20-Poly1305 with associated data) | `test-vectors/licensed.json` |
| pay/1 messages, valid and invalid (NFX-07 §2) | `test-vectors/pay1.json` |
| Gossip envelope vector | `test-vectors/gossip.json` |
| Derived identifiers (namespaces, topics, infohash) | `test-vectors/derived.json` |
| `hyperdht` beacon endpoints, valid and invalid, `renditions` included (NFX-12 §2) | `test-vectors/beacon-hyperdht.json` |
| `stun` beacon endpoints, valid and invalid (NFX-10 §1) | `test-vectors/beacon-stun.json` |
| Mesh signaling: rooms and video rooms, room proofs, presence, offer and answer, NIP-44 v2 (NFX-10 §§6, 6.9) | `test-vectors/mesh-signal.json` |
| Mesh signaling events that MUST be rejected or ignored (NFX-10 §6.5) | `test-vectors/mesh-signal-invalid.json` |
| File channel: every message, a transfer, `have`, a `beacons` answer, and the beacons a reader takes with their tier (NFX-10 §6.10) | `test-vectors/file-channel.json` |
| File channel messages that MUST close the channel, and beacons a reader MUST refuse (NFX-10 §6.10) | `test-vectors/file-channel-invalid.json` |
| STUN service announcements, valid and invalid (NFX-10 §1) | `test-vectors/stun-announcement.json` |
| STUN server selection, and the addresses a client may take from Nostr (NFX-10 §1) | `test-vectors/stun-select.json` |
| STUN at a relay's own host, from its NIP-11 `nfx.stun_port`, and its place in the selection (NFX-10 §1) | `test-vectors/relay-stun.json` |
| Seeder lookup asks and tells, valid at `now`, with events on each limit (NFX-17 §§1–2, §7) | `test-vectors/lookup.json` |
| Seeder lookup events that MUST be rejected or ignored (NFX-17 §2, §7) | `test-vectors/lookup-invalid.json` |
| `https` endpoints naming their renditions, valid and invalid (NFX-03 §4) | `test-vectors/beacon-renditions.json` |
| `nfx/files/1` messages, valid and invalid (NFX-12 §4) | `test-vectors/files1.json` |
| Seeder ratings, valid (NFX-16 §1) | `test-vectors/ratings.json` |
| Invalid seeder ratings (every one MUST be rejected; NFX-16 §1) | `test-vectors/ratings-invalid.json` |
| Seeder rating scores (NFX-16 §4) | `test-vectors/ratings-scoring.json` |
| Generator (source of truth) | `test-vectors/generate.py` (with `pay1.py`, `ratings.py`, `meshsig.py`, `stunad.py`, `lookup.py`, `filechan.py`, `playlists.py`) |

Vectors use throwaway keys whose *secret is published in the file* — never use them
elsewhere. Regenerate and re-verify (needs `coincurve`):

```sh
python3 test-vectors/generate.py            # regenerate
python3 test-vectors/generate.py --verify   # byte-exact re-check
```

## 8. Conformance levels

- **L1 — catalog reader**: validates manifests per NFX-02 §4; honors `n`-tag
  isolation (NFX-01 §3); ignores unknown tags.
- **L2 — watcher**: L1 + fetches/verifies per NFX-05 §4 + at least one of (NFX-06
  iroh | NFX-12 HyperDHT | NFX-05 §6 origin) + NFX-07 pays or handles 402 correctly.
- **L3 — seeder**: L1 + NFX-03 beacons at TTL policy + NFX-05 §5 verified pinning +
  NFX-06 collection serving (or bridge, NFX-10 §2, or NFX-12 file serving) + NFX-07
  verification duties §3 (window enforcement included).

A claim of L2 or L3 through NFX-12 is made against its fixtures and the cross-implementation run
of NFX-12 §8.
- **L4 — mint**: NFX-09 all four endpoints + NUT-03/08/11/12 interop + NUT-06
  advertisement per NFX-09 §1.
- **L5 — scoped relay**: NFX-04 §§1–3 including NIP-40 and the rate-limit table. A relay
  that admits mesh signaling (NFX-04 §1, a MAY) also claims its checks and rate limits, and
  is tested against the signaling vectors as a relay: every event of `mesh-signal.json`
  admitted; of `mesh-signal-invalid.json`, every rejected case a reader rejects before
  decrypting refused except `other-room`, the ones only the receiver can reject (it alone
  decrypts) and `other-room` carried; `not-for-us` carried and every other ignored case
  refused. A relay that admits STUN service announcements (NFX-04 §1, a MAY) also claims
  their checks and limits, and is tested against `stun-announcement.json` as a relay: every
  valid event admitted when it serves one of the event's networks, refused as out of scope
  when it serves none, and every invalid one refused.

A README badge that doesn't name a level is non-claim.

Seeder ratings (NFX-16) are optional and no level requires them. A claim names them beside a
level ("L2 + NFX-16") and passes the three `ratings*.json` vector files.

STUN servers named over Nostr (NFX-10 §1) are optional too, and no level requires them: a
client that uses them claims it beside a level ("L2 + NFX-10 §1 STUN") and passes
`stun-select.json`. A client that reads announcements, to show the directory they form, also
passes `stun-announcement.json` as a reader. A client that uses the STUN servers of the
relays it signals through (`nfx.stun_port`, NFX-04 §3) also passes `relay-stun.json`.

Keeping and seeding what is watched (NFX-18) is optional, and no level requires it. A watcher
that keeps what its user watches or downloads and seeds it claims it beside a level
("L2 + NFX-18") against NFX-18 §8's checklist. If it emits a `hyperdht` endpoint, it passes the
`renditions` cases of `beacon-hyperdht.json`.

## 9. Canonical JSON (`canon`)

The suite's one canonicalization, used wherever an NFX-defined JSON object is signed
(NFX-06 §4 gossip envelopes, NFX-08 §5 vouchers). Freezes with its first user, NFX-06, so
not before nfx 0.10.0 (it was frozen with it from M1 until 2026-11-27).
Nostr event ids are **not** `canon`; they use NIP-01's own serialization.

`canon(value)` is the UTF-8 encoding of:

- **object** — `{`, then members sorted by key, compared as sequences of Unicode code
  points (identical to comparing their UTF-8 bytes), each as `canon(key):canon(value)`,
  separated by `,`, then `}`. Duplicate keys make the value non-canonicalizable.
- **array** — `[`, elements in their given order separated by `,`, `]`.
- **string** — `"`, the characters, `"`. Escape exactly these: `"` → `\"`, `\` → `\\`,
  U+0008 → `\b`, U+0009 → `\t`, U+000A → `\n`, U+000C → `\f`, U+000D → `\r`, and
  every other code point below U+0020 → `\u00xx` with lowercase hex. Every other
  code point, U+007F and all non-ASCII included, is written as itself (no `\/`, no
  `\uXXXX` for non-ASCII).
- **number** — integers only, in `[-(2^53 − 1), 2^53 − 1]`, written in shortest
  decimal form (no `+`, no leading zeros, no fraction, no exponent). A received
  object whose JSON text contains a number with a fraction or exponent part, the
  token `-0`, or an integer outside that range, is non-canonicalizable. (Parsers
  disagree about `-0`: `serde_json` reads it as a float, Python as the integer 0.
  Rejecting it removes the disagreement.)
- **text** — the received JSON text MUST be valid UTF-8 without lone surrogates,
  including in `\u` escapes.
- **true**, **false**, **null** — as written.

No whitespace appears anywhere outside strings. A verifier that meets a
non-canonicalizable value MUST reject the signed object; it MUST NOT round or
normalize it. This rule equals Python's
`json.dumps(v, sort_keys=True, separators=(",", ":"), ensure_ascii=False)` and Rust
`serde_json::to_string` of a `serde_json::Value` (without the `preserve_order`
feature), both restricted to the integer domain above. JavaScript implementations
must sort keys by code point explicitly, because `Array.prototype.sort` compares
UTF-16 code units. `test-vectors/canon.json` pins the edge cases.

## Changelog

- 2026-09-16 — initial (M0).
- 2026-09-16 — review pass: error-code table now enumerates every code with its home
  section; infohash registered; verify command shown.
- 2026-09-23 — ADR 0008: wire token `nfx` everywhere (namespaces, ALPNs, headers,
  capability keys). iroh series pinned (iroh/iroh-relay 1.x, iroh-blobs 0.103,
  iroh-gossip 0.101) with self-hosted `iroh-relay` (plan amendment 9). p2p-media-loader
  v4 and the NFX-12 Hypercore stack pinned. Endpoint-type and capability-key registries
  added, along with the `bad-lock` code, the new NFX-05 §6 paths and `canon` (§9, moved
  here from NFX-08 §5 and made exact). New vectors: invalid manifests, canon, voucher,
  gossip envelope, derived identifiers.
- 2026-09-23 — decisions after A1 (ADR 0008 addendum): the web stream swarm ID and
  tracker infohash replace the per-video web infohash; the ticket string form is pinned;
  `unknown-root` → `unknown-video`; new code `below-fee`; NUT-08 listed (blank outputs).
- 2026-09-23 — licensed-mode encryption vector added (NFX-08 §2 associated data).
- 2026-09-24 — M1 freeze candidate: `tickets.json` (real iroh tickets and collection hashes,
  encoded independently of iroh by the generator and checked against iroh-blobs 0.103);
  the beacon vector's placeholder tickets are replaced. The generator now needs `blake3`.
- 2026-09-24 — **M1 freeze**: NFX-02, 03, 04, 05 and 06 frozen (sovtech). The pins they rest
  on are the iroh 1.x series with iroh-blobs 0.103.x (the `BlobTicket` layout in NFX-06 §2)
  and iroh-gossip 0.101.x (§4), plus the vectors as of this date, including `tickets.json`
  and `deletion.json`.
- 2026-09-24 (M2.0) — `overpaid` also covers a pay/1 `pay` above chunks × price (NFX-07
  §3). New vector file `pay1.json` (NFX-07 §2 message rules).
- 2026-09-24 (M2.0 audit) — new payment codes `bad-token`, `banned` and `bad-session`
  (NFX-07 §3).
- 2026-09-24 (M2.0 second audit) — new payment code `mint-unavailable`. `unknown-video`
  also answers a pay/1 `hello`. `spent`, `bad-token`, `banned` and `bad-session` are
  reworded to NFX-07 §3 as reworked. The HTTP surface loses `X-NFX-Accepted` and
  `X-NFX-Session` and gains `503` (NFX-07 §4: one payment per request).
- 2026-09-24 (M2.0 fifth audit) — `bad-token` lists more than 64 proofs; `banned` lasts
  `ban_ttl`; `mint-unavailable` is answered within 60 s of arrival, and a late claim is
  credited; `bad-session` counts waiting sessions (NFX-07 §3).
- 2026-09-24 (M2.0 seventh audit) — `mint-unavailable` lists every case NFX-07 §3 answers
  it for: an unreachable mint, the seeder's own swap error, and the 60 s deadline.
- 2026-09-25 (M2.0 thirteenth audit) — `mint-unavailable` also lists a swap refused as
  pending, and a payment refused without a swap while an earlier outcome on the account
  is unknown (NFX-07 §3).
- 2026-09-29 (M2.0 twenty-ninth audit) — §5 writes the hash-addressed paths under an
  origin's base URL, as NFX-05 §6 and NFX-07 §4 do (was: from a host's root).
  `bad-token`'s locked proofs are open mode's: a licensed video's proofs are P2PK-locked
  and judged `bad-lock` (NFX-08 §4.1).
- 2026-10-21 (ADR 0101) — NFX-12 becomes the HyperDHT profile: endpoint type `hyperdht` and its
  `bind` message, the `nfx/files/1` protocol and its type indices, the pay/1 Protomux type; `hyper`
  deprecated; the per-video topic is MAY and is the 32-byte digest (the row used to leave hex or
  bytes open). The Hypercore stack pin becomes a HyperDHT wire pin. L2 and L3 accept NFX-12. New
  vectors `beacon-hyperdht.json` and `files1.json`.
- 2026-11-04 (ADR 0104) — NFX-16, seeder ratings: kind 7368 listed as profiled (it is
  `nostr-identity`'s), new vectors `ratings.json`, `ratings-invalid.json` and
  `ratings-scoring.json` (source `test-vectors/ratings.py`), and an optional claim beside a
  conformance level.
- 2026-11-09 (issue #71) — beacon endpoint type `stun` (NFX-10 §1): the STUN server a
  seeder answers on, for browsers' `iceServers`. Readers that do not implement it skip it.
- 2026-11-09 (issue #71, phase 1) — kind 25050 listed as profiled by NFX-10 §6 (it is the
  NIP-DC draft's), with the protocol identifier `nfx-mesh/1`; the mesh room derivation and
  signaling rows. New vectors `mesh-signal.json` and `mesh-signal-invalid.json` (source
  `test-vectors/meshsig.py`), and `beacon-stun.json` for the `stun` endpoint.
- 2026-11-09 (nutflix-pear#97) — the `https` endpoint gains an optional `renditions`
  (NFX-03 §4): the renditions its origin serves, absent meaning every one. Readers that do
  not implement it ignore it (NFX-01 §4). New vectors `beacon-renditions.json`.
- 2026-11-18 (issue #96) — L5 covers a scoped relay that admits kind-25050 mesh signaling
  (NFX-04 §1 as amended in place): it is tested against `mesh-signal-invalid.json` as a
  relay. No vector changes.
- 2026-11-19 (issue #104) — kind 33478, the STUN service announcement (NFX-10 §1),
  registered as ours: addressable, `d` = `ip:port`, `n`, `expiration` at most 24 h on. L5
  covers a scoped relay that admits it (NFX-04 §1 as amended in place 2026-11-19); a client
  that uses STUN servers named over Nostr claims it beside a level. New vectors
  `stun-announcement.json` and `stun-select.json` (source `test-vectors/stunad.py`).
- 2026-11-24 (ADR 0107) — NFX-10 §1 selects STUN servers from the creator's beacon only, so
  a client that claims "NFX-10 §1 STUN" passes `stun-select.json`, whose cases change shape,
  and passes `stun-announcement.json` only if it reads announcements. Kind 33478 is
  unchanged.
- 2026-11-24 (ADR 0108) — the relay NIP-11 `nfx` object gains an optional `stun_port`
  (NFX-04 §3 as amended in place 2026-11-24): the UDP port on which the relay's own host
  answers STUN. A client that uses its relays' STUN servers (NFX-10 §1) also passes the new
  `relay-stun.json` (source `test-vectors/stunad.py`). `stun-select.json` is unchanged.
- 2026-11-26 (decision record 0110) — NFX-18, keeping and seeding what is watched: an optional
  claim beside a level. The `hyperdht` endpoint gains an optional `renditions` (NFX-12 §2), with
  the `https` endpoint's rule; `beacon-hyperdht.json` gains 2 valid and 7 invalid cases for it,
  and the beacon schema checks it as it checks `https`'s.
- 2026-11-27 — NFX-01 to NFX-06 return from Frozen to Draft: no document is frozen before nfx
  0.10.0 (`README.md`, status model). No kind, constant, pin, schema or vector changes with
  it. `canon` (§9) freezes with NFX-06, as before.
- NFX-17 (decision record 0105, decided 2026-11-22) — kind 20465, seeder lookup (an ask and a
  tell, ephemeral), with its vectors `lookup.json` and `lookup-invalid.json` (source
  `test-vectors/lookup.py`); a scoped relay that carries it lists the NIP-11 role `lookup`
  (NFX-04 §3, changed in place with it).
- 2026-12-01 (ADR 0112) — §3 registers the web video room ID (NFX-10 §6.9) and the file
  channel `nfx-files/1` (NFX-10 §6.10), whose types 0 to 3 are NFX-12 §4's. Their vectors,
  `file-channel*.json` and `mesh-signal.json`'s `video_rooms`, join §7 with their generator.
- 2026-12-08 — §7's file channel rows and `video_rooms` are no longer pending: the vectors and
  `filechan.py` came with the reference implementation. No kind, constant or schema changes.
- 2026-12-20 (nutflix #101) — §4: the iroh series moves together. iroh and iroh-relay stay
  1.x (1.5.0 now), iroh-blobs goes from 0.103.x to 0.105.x and iroh-gossip from 0.101.x to
  0.103.x. The wire is unchanged (§4 says why), and so are the ALPNs, kinds, constants,
  schemas and vectors. §4 declares the previous series wire-compatible under NFX-06 §5.
- 2026-12-23 — §7 lists five vector files it left out (`manifest-open.json`, `deletion.json`,
  `beacon-invalid.json`, `hashlist-invalid.json` and `tickets.json`) and the generator's
  `lookup.py`. No vector, kind, constant or schema changes.
- 2026-12-28 — `hashlist.json` gains playlists that MUST be accepted (`valid_playlists`), and
  `hashlist-invalid.json` a hash list and many playlists that MUST be rejected, and files that
  MUST be because they hide a playlist (`files`): NFX-05 §§2, 3.1 and 4 as changed that day
  (source `test-vectors/playlists.py`). No kind, constant or schema changes.
