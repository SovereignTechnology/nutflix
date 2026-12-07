# The NFX protocol suite

NFX documents are the standard for a Nostr-identified, peer-seeded video network where
seeders are paid per delivered chunk in Cashu ecash, with an optional per-video
licensing mode. Anyone can implement a watcher, seeder, relay, mint, or indexer
against these documents alone. The first product built on NFX is called nutflix; no
wire identifier carries that name (the wire token is `nfx`, NFX-01 §2), so a product
rename never touches the protocol.

The suite is normative for the architecture described in ADR 0006, and ADR 0008 sets
the multi-network build plan. The TypeScript desktop app is a different design on the
Holepunch stack, in its own repository (`nutflix-pear`, formerly `nutflix-demo`; the
snapshot once mirrored here is at the tag `demo-base`). Since ADR 0101 it is becoming a
**second, independent NFX implementation** over NFX-12, beside its own legacy protocol,
which stays as it is; the specs cite that legacy protocol only where its operational
lessons are normative.

**Scope:** NFX is a multi-platform protocol. Implementations include native clients
(iroh), browsers (WebRTC mesh), origin HTTPS servers, scoped relays, mints and an
optional HyperDHT profile (NFX-12). No
conformance level (L1–L5) requires Pear — or any specific runtime, app framework, or
desktop shell.

## Reading order

| Doc | Title | Status | Freezes |
|---|---|---|---|
| NFX-01 | Networks & versions | Draft (was Frozen at M0, 2026-09-23 to 2026-11-27) | 0.10.0 |
| NFX-02 | Catalog manifest (kind 38504) | Draft (was Frozen at M1, 2026-09-24 to 2026-11-27) | 0.10.0 |
| NFX-03 | Availability beacons (kind 20464) | Draft (was Frozen at M1, 2026-09-24 to 2026-11-27) | 0.10.0 |
| NFX-04 | Scoped relay profile | Draft (was Frozen at M1, 2026-09-24 to 2026-11-27; amended in place 2026-11-18, #96, 2026-11-19, #104, and 2026-11-24, ADR 0108) | 0.10.0 |
| NFX-05 | Segments & content integrity | Draft (was Frozen at M1, 2026-09-24 to 2026-11-27) | 0.10.0 |
| NFX-06 | iroh transport profile | Draft (was Frozen at M1, 2026-09-24 to 2026-11-27) | 0.10.0 |
| NFX-07 | Payments — open mode | Draft | M2 |
| NFX-08 | Payments — licensed mode & vouchers | Draft | M3 |
| NFX-09 | Split-mint extension (mint API) | Draft | M3 |
| NFX-10 | Web transport profile | Draft | M4 |
| NFX-11 | Registry, schemas, test vectors, conformance | Living | per-milestone |
| NFX-12 | HyperDHT transport profile (optional) | Draft | later |
| NFX-16 | Seeder ratings (kind 7368; optional) | Draft | — |
| NFX-17 | Seeder lookup (kind 20465; optional) | Draft | — |
| NFX-18 | Keeping and seeding what is watched (optional) | Draft | — |

**No document is frozen before nfx 0.10.0.** The last column is when a document is meant to
freeze: 0.10.0 for NFX-01 to NFX-06, which were frozen at M0 and M1 and returned to Draft on
2026-11-27; the milestones named for the others give their order, and none comes before 0.10.0.

NFX-13 to NFX-15 are reserved for documents not yet written: creator-managed mode
(ADR 0100), the creator share (ADR 0102) and channel payments (ADR 0104).

Lower numbers are dependencies of higher numbers. NFX-01 and NFX-05 are the two every
implementation needs.

## Status model

- **Draft** — under construction; anything may change in place.
- **Frozen@M\<n\>** — normative for that milestone's implementations. Changes to a
  frozen document require a namespace/spec-version bump per NFX-01 §4, never an edit in
  place. Typos and clarifications that change no behavior may be fixed in place and are
  listed in the doc's changelog section. **No document is Frozen before nfx 0.10.0** (the
  maintainer's decision, 2026-11-27): until then every document is Draft or Living. NFX-01
  to NFX-06 were Frozen from M0 and M1 until that day; the three amendments of NFX-04 in
  the changelog below were made as exceptions under that freeze.
- **Stable** — two independent implementations interoperate against it.
- **Final** — submitted upstream (NIP for the nostr documents, NUT extension for the
  mint API) or explicitly declared self-standing.
These states describe the documents, not the code. For what is built and the current
milestone, see `docs/nfx/status.md`.


## Conformance

L1 reader · L2 watcher · L3 seeder · L4 mint · L5 scoped relay — checklists in
NFX-11. "NFX-compatible" without a level means nothing; claim a level.

## Style

Key words **MUST/SHOULD/MAY** per RFC 2119. Every wire format has a worked example and,
where signatures are involved, a regenerable test vector in `test-vectors/`
(`test-vectors/generate.py` is the source of truth). JSON payloads have schemas in
`schemas/`.

## License

Specification text in this directory is public domain (CC0). Code referencing it keeps
the repository license. Rationale and full context: `docs/decisions/0006-*` (f).

## Changelog

- 2026-09-16 — initial suite (ADR 0006).
- 2026-09-23 — brand-neutral wire token `nfx` and NFX-01 re-freeze; NFX-12 added as
  Draft; the demo described in the present tense (it is still being built). ADR 0008.
- 2026-09-23 — decisions after the A1 spikes (ADR 0008 addendum): per-rendition web
  swarms, paid iroh delivery per member, mint state keyed by manifest address, voucher
  presenter binding, no "any mint", fees off the top, seeder blank outputs.
- 2026-09-24 — M1 freeze: NFX-02, NFX-03, NFX-04, NFX-05 and NFX-06 are Frozen (M1).
  Real iroh tickets are pinned byte for byte (`test-vectors/tickets.json`), targeted
  deletions are specified (NFX-02 §6, NFX-04 §1; `test-vectors/deletion.json`), and the
  JSON schemas are checked against the vectors in CI. From here a behavior change needs a
  `specver` bump (NFX-01 §4); clarifications that change no behavior are edited in place.
  Record: `docs/nfx/freeze-m1-candidate.md`.
- 2026-10-11 — the mirror of the demo is removed from this repository (ADR 0008
  amendment). No NFX document changes; the paragraph above that named `packages/` now
  names the demo's own repository.
- 2026-11-04 — NFX-16 (seeder ratings) added as Draft, optional, after ADR 0104: the
  `nostr-social-memory` rating record (kind 7368) with scope `nfx.seeder`. Publishing is
  off by default. New vectors `ratings*.json`.
- 2026-11-18 — **an exception to the freeze rule**: frozen NFX-04 is amended in place so a
  scoped relay MAY carry kind-25050 mesh signaling (NFX-10 §6) as an ephemeral. Additive
  and optional: no artifact or reader changes, and a relay that does not admit it is as
  conformant as before. Decided by the maintainer (sovtech) over a `specver` bump, which would have changed
  every room key and republished every manifest. Record: issue #96 and NFX-04's changelog.
- 2026-11-19 — **a second exception to the freeze rule**: frozen NFX-04 is amended in place
  so a scoped relay MAY carry STUN service announcements (kind 33478, NFX-10 §1) for its
  networks, kept until they expire. Additive and optional, like the first: no artifact or
  reader changes, and a relay that does not admit them is as conformant as before. Decided by
  the maintainer (sovtech) over a `specver` bump and over reading announcements from general
  relays only. Record: issue #104 and NFX-04's changelog. NFX-10 §1 (Draft) gains the
  announcement and the rules by which clients use STUN servers named over Nostr; NFX-11
  registers kind 33478.
- 2026-11-22 — NFX-17 (seeder lookup) added as Draft, optional, after ADR 0105: a viewer asks
  who seeds a video and seeders answer at once with their signed beacon (kind 20465). No frozen
  document changes in this entry; a scoped relay can carry the kind only after a separate in-place
  amendment to NFX-04. New vectors `lookup*.json`. Issue #113.
- 2026-11-24 — **a third exception to the freeze rule**: frozen NFX-04 §3 is amended in place
  so a scoped relay's NIP-11 `nfx` object MAY carry `stun_port`, the UDP port on which the
  relay's own host answers STUN Binding requests. Additive and optional, like the first two: a
  relay without the field is as conformant as before, and so is a reader that ignores it.
  Decided by the maintainer (sovtech) over a `specver` bump. Record: decision record 0108 and
  NFX-04's changelog. NFX-10 §1 (Draft) gains STUN at the relays a client signals through;
  NFX-11 registers the field.
- 2026-11-26 — NFX-18 (keeping and seeding what is watched) added as Draft, optional, after
  decision record 0110: a watcher keeps what its user watches for a minute or downloads, and
  seeds the renditions it holds, with no private address announced, keys of its own, and a
  notice and a switch for its user. NFX-12 (Draft) gains an optional `renditions` on the
  `hyperdht` endpoint. No frozen document changes: NFX-03 §4 already defines a seeder of some
  renditions.
- 2026-11-27 — **nothing is frozen before nfx 0.10.0.** NFX-01 to NFX-06 return from Frozen
  (M0, M1) to Draft; no text in them changes with this entry. The maintainer's decision
  (sovtech). Where things stood that day: the network is the testnet, NFX-04 had been amended
  in place three times between 2026-11-18 and 2026-11-24 as exceptions to the freeze, and
  findings were open against NFX-05, -06, -10 and -11. From here until 0.10.0 a change to
  any document is an edit in place with a line in its changelog and a regenerated vector
  where it touches one. At 0.10.0 the documents that are ready are frozen again, and NFX-01
  §4's gate applies from then.
- 2026-12-01 — **a browser needs no origin to start** (ADR 0112). NFX-05 §6 (Draft) no longer
  counts "browser genesis" among the reasons a network needs an origin, and having one becomes
  a SHOULD; §2 lets a hash list come from a peer too, trusted only because it hashes to `root`,
  and limits `renditions` to 32 and a hash list to 16 MiB (the cap readers already applied).
  NFX-10 §§6.9–6.10 (Draft) add the video room and the file channel that carry start-up files
  between peers, NFX-03 §5 (Draft) counts what a peer's `have` names among the renditions a
  source holds, and NFX-11 registers both.
