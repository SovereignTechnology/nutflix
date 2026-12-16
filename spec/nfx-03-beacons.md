# NFX-03 — Availability beacons (kind 20464)

**Status: Draft** (was Frozen at M1, 2026-09-24 to 2026-11-27) · 2026-09-24 · depends on NFX-01, NFX-02

High-churn "I have these bytes right now" announcements. Nostr is the
censorship-resistant fallback for swarm discovery; native mechanisms (iroh gossip,
NFX-06; WebRTC trackers, NFX-10) are faster and preferred when available.

## 1. Event shape

| Field | Value |
|---|---|
| `kind` | **20464** (ephemeral range 20000–29999; relays MUST NOT store per NIP-01) |
| `pubkey` | the seeder's identity key |
| `content` | JSON per §4 (schema: `schemas/beacon-content.schema.json`) |
| `created_at` | emission time; MUST be within ±15 min of now or clients discard |

Required tags (each exactly once):

```
["n", "<namespace>"]                                   # NFX-01 §3
["a", "38504:<creator-pubkey>:<namespace>:<video-id>"] # the manifest this serves
["expiration", "<created_at + TTL>"]                   # NIP-40; TTL ∈ [60, 120] s
```

Optional tags: `["t", "nfx"]` (cosmetic). Publishers add no other tags, and readers
ignore tags they do not know (NFX-01 §4). No payments, no media.

## 2. Semantics

- Ephemerality is the retention policy: scoped relays (NFX-04) forward live and never
  persist; NIP-40's `expiration` prunes anything that leaked onto a storing relay.
- Ordering: under the §3 republish rule, up to two not-yet-expired beacons for the
  same `(seeder pubkey, a-tag)` pair are *expected* in steady state — this is normal,
  not an error. A client considers only the newest `created_at` among them.
- A seeder stops announcing by simply stopping. An explicit `["clear","1"]`-style
  tombstone is deliberately absent: 120 s of staleness is cheaper than anti-replay.

## 3. Publishing discipline (seeder)

- Republish at **TTL/2** (e.g. TTL 120 → every 60 s). Faster republish gains nothing
  and hits NFX-04 rate limits; slower causes dropouts.
- Publish only to the network whose namespace matches the manifest (NFX-01) and only
  for manifests whose hash list root you actually verified at pin time (NFX-05 §5).

## 4. Content schema (summary; schema file is normative)

```json
{
  "v": 1,
  "video": "<namespace>:<video-id>",
  "endpoints": [
    {
      "t": "iroh",
      "node": "<64-hex iroh endpoint id (ed25519 public key)>",
      "relay": "<iroh relay URL or empty>",
      "addrs": ["host:port", "…"],
      "tickets": { "720p": "<iroh BlobTicket for that rendition's HashSeq>", "meta": "<… the meta collection's>" }
    },
    { "t": "https", "url": "https://seed.example/nfx", "renditions": ["720p"] }
  ],
  "chunks": "all",
  "price_hint": 1,
  "accepts_mints": ["https://mint.example"],
  "free": false
}
```

- `video` MUST equal the `a` tag's d component (redundant on purpose: content is
  self-describing when mirrored off-relay).
- `endpoints[].t`: `iroh` (NFX-06), `https` (origin-style: `url` is the origin's base
  URL, under which NFX-05 §6 serves `GET <base>/<sha256>`), `webrtc` (bridge, NFX-10
  §2), `stun` (a STUN server for browsers, NFX-10 §1), `hyperdht` (optional HyperDHT
  profile, NFX-12; `hyper` is its deprecated predecessor). Several may be present; at least
  one MUST be. New endpoint types are non-breaking additions (NFX-01 §4): a client MUST
  skip endpoints whose `t` it does not implement, and MUST NOT reject the beacon because
  of them. The registry of `t` values is NFX-11 §3.
- **Which renditions an endpoint serves.** A seeder may hold only some renditions of a
  video. It then holds the hash list, every playlist (the master's too), thumb and
  subtitle file (NFX-06 §2's meta collection), and every `init` and `segment` file of each
  rendition it holds, and each endpoint says which renditions it serves:
  - an `iroh` endpoint carries one ticket per held rendition, and `meta` (NFX-06 §2);
  - a `webrtc` endpoint's `renditions` lists the swarms its bridge joins (NFX-10 §2);
  - an `https` endpoint MAY carry `renditions`, the ids of the renditions whose `init` and
    `segment` files its origin serves. Absent, the origin serves every rendition. Present,
    it is a non-empty array of distinct rendition ids, none `meta`; a reader that
    implements it rejects a malformed one as it rejects any malformed known endpoint, and
    a reader that does not ignores it (NFX-01 §4) and reads the origin as serving every
    rendition. Such an origin still serves the hash list and every meta file, so a player
    can read the master playlist, and answers `404` for another rendition's files.
- **Which addresses an `iroh` endpoint names** (amended 2026-11-26, decision record 0114).
  `addrs`, and the direct addresses inside each ticket (NFX-06 §2), are where the seeder can be
  dialled. A beacon sent to a relay the seeder reaches at a public address SHOULD name there
  only public unicast addresses and the addresses the operator configured as external, as
  given. Private (RFC 1918), shared (100.64.0.0/10), loopback, link-local, unique-local
  (fc00::/7), documentation and other special-purpose addresses go only in a beacon sent to a
  relay the seeder reaches at an address of its own host or networks (loopback, private,
  shared, link-local or unique-local), such as one it embeds or one on its LAN or VPN; when the
  two differ, it signs one beacon for each, and dates the one for its own networks a second
  after the other, so that a reader that keeps a seeder's newest beacon (§5) and reads relays
  of both kinds keeps it, whichever arrives first. The class is that of the address the connection to
  the relay reached, not of the relay URL's host name, and a relay whose class is not known is
  treated as public. Readers are unchanged: a beacon that names fewer addresses is as valid,
  and a reader on the seeder's own network learns the others from the beacon on that network's
  relay.
- `chunks`: `"all"` or an integer count of hash-list entries currently held (a seeder of
  some renditions counts the files above). Partial seeders are legal; clients prefer
  `"all"` but MAY fetch from partials.
- `tickets` key **`meta` is reserved** (the metadata collection, NFX-06 §2) and MUST
  NOT be a rendition id in the hash list; a hash list containing a rendition id
  `meta` is invalid.
- `price_hint`: integer sats per chunk this seeder charges right now (**non-binding**;
  the binding quote is the seeder's `quote` message in NFX-07 §2 — the hint exists for
  peer selection).
- `accepts_mints`: the mints this seeder accepts payment from, and only those.
  - It is REQUIRED and non-empty unless `free` is `true`. There is no "any mint" value:
    accepting any mint lets a watcher pay with tokens from a mint it runs itself.
  - For **licensed videos** it MUST be exactly the video's escrow mint (NFX-08 §4).
- `free`: `true` = donation seeder (e.g. an NFX-02 `free_seeder` serving licensed
  video after a zero-cost voucher); clients MUST NOT send it payments. Defaults to
  `false`. `chunks` is REQUIRED (no default).

## 5. Client use

1. REQ `{ "kinds": [20464], "#n": [ns], "#a": [a-tag…] }` against scoped relays, and
   SHOULD also against the general relays the client reads its catalog from (§7: seeders
   may announce there too). It merges what every relay returns by §2 (the newest live
   beacon per key), so a relay that is down costs nothing but its share.
2. Keep live table; drop on `expiration`; verify content against §4 loosely (this is
   untrusted data) — endpoints come from it, trust never does.
3. Prefer iroh endpoints when a ticket for the wanted rendition exists; fall back to
   https; fall back to waiting (re-REQ) — beacons are hints, not promises.
4. **Choosing a rendition.** A beacon *holds* a rendition when one of its endpoints serves
   it (§4): an `iroh` endpoint with a ticket for it, or a `webrtc` or `https` endpoint
   whose `renditions` names it or is absent. A source the client is configured with
   outside beacons, such as a page's own origin, holds every rendition unless the client
   knows otherwise. A peer a web page reaches over the file channel holds the renditions its
   `have` names whole, and those it names in part, which the page selects only as NFX-10
   §6.10 "Which levels" allows: before it restores the renditions it set aside, a rendition
   named in part only when no allowed rendition named whole has verified; after the restore,
   one named in part once it verifies, whether or not one named whole has verified.
   - A client MUST NOT select a rendition that no reachable source holds.
   - Among the renditions its bandwidth allows, it SHOULD prefer the one held by the most
     seeders. It counts seeders by distinct beacon key (`pubkey`), each by its newest live
     beacon only (§2), and bounds the count: it keeps a fixed number of keys per video (the
     reference player keeps 64).
   - Keys are cheap: one operator can announce under any number of them. The count is a
     hint about where the swarm is, not proof of how many hosts hold the bytes, and never
     a reason to trust a source (§7).

## 6. Relay set discovery

Scoped relays self-announce per NFX-04 §6 (NIP-66 kind 30166 carrying the `n` tag).
Clients bootstrap from a small seed list and then follow 30166 announcements; no list
edit in this spec is ever required to grow the relay set.

## 7. Security notes

- A beacon cannot poison (all payloads verify per NFX-05) and cannot overcharge
  (quotes verified in NFX-07). The worst beacon bugs are *withholding* and *noise*.
- **Beacons on general public relays, within a bound.** A seeder SHOULD publish its
  beacons to the network's scoped relays (NFX-04), and MAY also publish them to general
  public relays, so that the network keeps working when its scoped relays are
  unreachable. On each general relay, per seeder key, counted over the last minute:
  - at most **30 events** in total, beacons and NFX-17 tells together;
  - beacons at most **20**: 10 videos republished every 30 s (TTL 60, §3). A seeder with
    more videos SHOULD rotate which beacons go to general relays, so that each video is
    announced in turn, and keeps the full cadence on scoped relays;
  - NFX-17 tells at most **15**. Beacons stop at 20, so **10** of the 30 are always left
    for tells; tells MAY use what beacons leave of their 20, up to 15, so beacons always
    keep room for **15**. Within the bound neither pushes the other out: a flood of asks
    leaves the beacons at least 15 a minute, and a large catalog leaves the tells their 10.

  **What a beacon on general relays promises.** Which general relays a seeder publishes to is
  its own choice (this section says only that it MAY), and a client reads beacons from the
  general relays it reads its catalog from (§5). So such a beacon reaches a client only when
  the two share a relay. The path a client always reads is the scoped relays; a beacon on
  general relays is a second path that improves the odds when the scoped relays are
  unreachable, and is not a guarantee. (NFX-04 §4 has manifests mirrored to the relays
  clients read by default; beacons carry no such rule.)

  **Back-off, on every relay, scoped or general.** A `rate-limited:` answer (NIP-01 `OK`
  false) to a beacon or to a tell, or a `blocked:` answer to a beacon, pauses the seeder's
  beacons and tells to that relay alike: for 1 minute from the answer, and each such answer
  after a pause doubles it, up to 30 minutes. An event that relay accepts after a pause
  ends the doubling, so the next pause is 1 minute again. A `blocked:` answer to a tell
  says the relay does not carry tells (NFX-17 §4 reads it the same way): it pauses only
  tells to that relay, for the same lengths on a count of their own, and beacons go on
  within their share. A tell the relay accepts after that pause ends its doubling; an
  accepted beacon says nothing about tells and does not. An answer to an event of a kind
  that is paused there is to one sent before the pause and changes nothing, so one burst
  of refusals is one pause and a late acceptance does not cut it short; no answer, and any
  other refusal, change nothing either. So a `rate-limited:` answer to a tell is the one
  way tells can hold back beacons: on that relay, for the length of the pause.

  Scoped relays are otherwise bound only by NFX-04 §2 and NFX-17's own limits. Why the
  bound: a busy network at TTL 60 is O(swarm) messages a minute, and a public relay
  rate-limits or bans a key or address that floods it (in testing, one refused the
  project's home address and another rate-limited it). The bound caps each seeder's share
  of each relay, so the volume a relay sees grows with the number of seeders that chose it,
  not with catalog size. This replaces the original "split by churn" rule, under which
  beacons lived only on NFX-04 relays and a network whose scoped relays were unreachable
  had no availability at all (decision record 0111).
- A general relay checks nothing: anyone can publish a kind-20464 event with any `n` and
  `a` there, for any video. Such a beacon is as untrusted as any other (§5 step 2): it can
  name endpoints that withhold or are slow, never bytes that verify (NFX-05). Scoped
  relays that admit beacons only for allow-listed creators' videos (NFX-04 §1) filter
  this noise; general relays do not, so a client SHOULD bound how many keys it keeps per
  video (§5 step 4) whatever relay they came from.

## Changelog

- Draft 2026-09-16 — initial.
- Draft 2026-09-16 (review fixes): steady-state double-beacon is expected, not an
  error; `accepts_mints` gain the licensed-mode escrow-mint restriction; xref and
  default-value nits.
- Draft 2026-09-23 — wire token `nfx` (ADR 0008 §2); `webrtc` and `hyper` endpoint
  types listed, and unknown endpoint types are skipped rather than rejected (the schema
  used to enumerate `t`, which would have made every new transport breaking). Required
  tags appear exactly once.
- Draft 2026-09-23 (sovtech's decision, ADR 0008 addendum): `accepts_mints` is
  required and non-empty unless `free`; the "absent means any" reading is gone. The
  `webrtc` endpoint follows NFX-10 §2 (per-rendition swarms, no `infohash`).
- Draft 2026-09-24 (M1 freeze candidate): the vector carries real iroh tickets
  (`tickets.json`, NFX-06 §2); extra tags are ignored by readers, never added by
  publishers; the content schema is checked against the vectors in CI.
- **Frozen at M1, 2026-09-24** (sovtech). From here on, a behaviour change needs a
  `specver` bump (NFX-01 §4); only clarifications that change no behaviour are edited in
  place. Record: `docs/nfx/freeze-m1-candidate.md`.
- 2026-09-29 (clarification, no behaviour change; M2.0 twenty-ninth audit,
  `docs/nfx/reviews/2026-09-24-m2.0-twenty-ninth-audit.md`): §4 says in words that an
  `https` endpoint's `url` is the origin's base URL, which `GET <base>/<sha256>` already
  meant; NFX-05 §6 and NFX-07 §4 define an origin by that base URL.
- 2026-10-21 (registry pointer, no behaviour change; ADR 0101): §4's list names `hyperdht`, the
  endpoint type of the rewritten NFX-12, and marks `hyper` deprecated. A reader that does not
  implement NFX-12 skips both, as before; the registry stays NFX-11 §3.
- 2026-11-09 (registry pointer, no behaviour change; issue #71): §4's list names `stun`, the
  endpoint type NFX-10 §1 defines. A reader that does not implement it skips it, as before;
  the registry stays NFX-11 §3.
- 2026-11-09 (addition, no `specver` bump: a new optional content field, NFX-01 §4;
  nutflix-pear#97, a video is now packaged in one rendition by default and seeders choose
  which they hold). §4: an `https` endpoint may name the renditions its origin serves
  (`renditions`; absent, every one), and a seeder of some renditions holds the hash list
  and every meta file, says per endpoint which renditions it serves, and counts `chunks`.
  §5: a client never selects a rendition no reachable source holds, and prefers, among
  those its bandwidth allows, the one most seeders hold, counted by distinct key, newest
  beacon per key, bounded. A reader without the field reads such an origin as serving every
  rendition and may then meet `404` for one it does not; the `iroh` and `webrtc` endpoints
  already said which renditions they serve. Vectors: `beacon-renditions.json`.
- 2026-11-26 (publisher rule, no `specver` bump: readers are unchanged; decision record 0114,
  issue #132). §4: an `iroh` endpoint sent to a relay the seeder reaches at a public address
  names only public addresses and configured external ones, in `addrs` and in its tickets;
  private, shared, loopback, link-local and unique-local addresses go only to relays reached at
  such an address, in a beacon signed apart and dated a second later. Until now nothing said
  which addresses a seeder names, and nutflixd named every interface address unless an external one
  was configured.
- **Returned to Draft, 2026-11-27** (the maintainer's decision, sovtech): no NFX document is
  frozen before nfx 0.10.0 (`README.md`, status model). This entry changes no rule. Until the
  document is frozen again, a change to it is an edit in place with a line in this changelog,
  and a regenerated vector where it touches one; the freeze gate of NFX-01 §4 does not apply
  to it until then.
- Draft (sovtech's decision of 2026-11-26, decision record 0111). §7: a seeder MAY publish
  beacons to general public relays as well as scoped ones, within a per-relay bound (30
  events a minute per key, beacons at most 20, NFX-17 tells 10 reserved and up to 15), and
  on any relay, scoped or general, pauses beacons and tells alike on a `rate-limited:` or
  `blocked:` answer, 1 minute doubling to 30, until the relay accepts again; the "split by
  churn" rule, under which beacons lived only on NFX-04 relays, is gone, and a note says
  what a general relay does not check, and what a beacon there promises. §5 step 1: a client SHOULD also read beacons from
  the general relays it reads its catalog from, and merges by §2. Why: on 2026-11-26 the
  network's one scoped relay was unreachable for 45 minutes and no client found any seeder.
  No artifact, schema or vector changes; a seeder that publishes to scoped relays only, and
  a reader that reads them only, behave as before and stay conformant.
- 2026-12-01 (ADR 0112, no `specver` bump: a new source a reader may count). §5: a peer a web
  page reaches over NFX-10's file channel holds the renditions its `have` names, those named
  in part as NFX-10 §6.10 "Which levels" allows, so a page with no origin may select a
  rendition its peers hold only in part (was: only beacons' endpoints and configured sources
  held renditions).
- Draft 2026-12-02 (sovtech's decision; decision record 0111, Decision 1). §7: a `blocked:`
  answer to an NFX-17 tell pauses only tells to that relay, on a count of its own that an
  accepted tell ends, and beacons go on within their share; a `rate-limited:` answer to
  either, and a `blocked:` answer to a beacon, still pause both. Why: a relay that does not
  carry kind 20465, as NFX-17 §4 reads `blocked:`, cost the seeder its beacons there for up
  to 30 minutes at a time. No artifact, schema or vector changes.
