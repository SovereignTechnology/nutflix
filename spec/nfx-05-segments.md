# NFX-05 — Segments & content integrity

**Status: Draft** (was Frozen at M1, 2026-09-24 to 2026-11-27) · 2026-09-24 · depends on NFX-01/02

The data plane. One content-addressed unit (a **file**) used identically by every
transport — iroh, HTTPS origin, and (NFX-10) WebRTC mesh — so all transports feed one
swarm economy and no implementation ever re-encodes between products.

## 1. Media profile

- Container: **fMP4/CMAF**. One **init segment** per rendition, then media segments.
- Baseline codecs (every publisher MUST offer): H.264 (`avc1`) at High profile or a subset
  of it (Main, Constrained Baseline), plus AAC-LC (`mp4a`) when the source has audio. Encoders signal the lowest
  profile a stream fits (x264's fastest presets emit Constrained Baseline even when High
  is requested), so `CODECS` MUST be read from the stream, never assumed.
- Optional renditions: AV1 (`av01`) or VP9 (`vp09`) video, Opus (`opus`) audio —
  labelled in the hash list; players pick.
- Segment duration: target 2 s, allowed 1–6 s; every media segment starts at an IDR
  (SAP type 1/2). Master playlist SHOULD set `EXT-X-INDEPENDENT-SEGMENTS`.
- One rendition set per video. ABR by switching renditions at segment boundaries.

Rationale: `.m4s` chunks are range/segment friendly, play via hls.js/MSE in browsers
and `mpv`/ffmpeg natively, and hash-addressed chunks dedupe across renditions.

## 2. The hash list (signed-by-reference integrity anchor)

The manifest (NFX-02) anchors one document: the **hash list**, whose sha256 is the
manifest's `root` tag. The hash list is fetched by `root` (so it is itself
hash-verified on arrival) from any origin, seeder or peer (NFX-10 §6.10), and a reader
MUST NOT trust it for any reason but that it hashes to `root`. Canonical address:
`GET <base>/<root-hex>`, `<base>` being an origin's base URL (§6).

Format: UTF-8 JSON (schema: `schemas/hashlist.schema.json`). No canonicalization
rules are needed — `root` commits to the exact bytes.

```json
{
  "v": 1,
  "video": "nfx:mainnet:1:salt-flats-dusk",
  "files": [
    { "name": "master.m3u8", "role": "playlist-master", "sha256": "…", "size": 412 },
    { "name": "r720.m3u8",   "role": "playlist",       "sha256": "…", "size": 631 },
    { "name": "init-720.mp4","role": "init",           "sha256": "…", "size": 877 },
    { "name": "…",           "role": "segment",        "sha256": "…", "size": 481233, "dur_ms": 2000 }
  ],
  "renditions": [
    { "id": "720p", "playlist": "r720.m3u8", "bandwidth": 2500000,
      "codecs": "avc1.64001f,mp4a.40.2", "resolution": "1280x720" }
  ]
}
```

Rules:

- `v` = 1. `video` MUST equal the manifest's `<namespace>:<video-id>`.
- `files[].name` values are unique within a hash list: a name identifies one position,
  and licensed mode binds ciphertext to it (NFX-08 §2).
- `files` covers **everything**: master playlist, per-rendition playlists, inits,
  segments, optional `thumb`/`subtitle` roles. `role` ∈
  {`playlist-master`,`playlist`,`init`,`segment`,`thumb`,`subtitle`}.
- A sha256 listed as `playlist-master` or `playlist` is listed under no role but these two, so
  a reader that finds a file by its hash knows whether it is a playlist (§4).
- Segment entries SHOULD carry `dur_ms`; playlist entries are generated content
  (§3), not fetched names — their *bytes* still ride the same hash-addressed plane.
- `segs` in the manifest MUST equal `len(files)`.
- `renditions` has 1 to 32 entries, so a peer can name each in a file channel's `have`
  (NFX-10 §6.10).
- A hash list is at most 16 MiB (16,777,216 bytes). A packager MUST NOT write a longer one,
  and a reader reads at most that much of one from any source, origin or peer (NFX-10 §6.10,
  NFX-12 §4), so every valid hash list reaches every reader.
- `renditions[].id` values are unique, and `meta` is reserved (NFX-03 §4).
  `renditions[].playlist` MUST equal the `name` of a `files` entry whose role is
  `playlist`. No two renditions name the same playlist, and their playlists' sha256
  values are distinct, so a playlist's content name identifies its rendition (NFX-10
  §2).
- Licensed mode: hashes are of **stored (ciphertext)** bytes per NFX-08 §2 — so §4
  verification always runs on stored bytes, identically in both modes. (Decryption
  later contributes its own AEAD authentication on open; the sha256 anchor is
  unchanged.)

## 3. Playlists are derived, segments are content-addressed

Within every playlist file, URIs MUST be content names:

- `EXT-X-MAP:URI="<init-sha256>.mp4"`
- segment lines: `<segment-sha256>.m4s`

A resolver maps `<hex>.<ext>` → the `files` entry with that sha256 (any transport).
Publishers MUST NOT use content names that are not in `files`. Playlists whose URIs
are path-like (`seg/0001.m4s`) are invalid. Every `URI` attribute of every tag counts,
and a tag with more than one `URI` attribute is invalid: players disagree on which
duplicate wins (hls.js takes the last), so a checker that reads only one would pass a
URI the player then fetches. This keeps any hash-addressed source
sufficient to play from with zero rewriting.

### 3.1 What a playlist may contain

Players do not read a playlist alike: FFmpeg ends a line at a lone CR, hls.js finds a tag in
the middle of a comment, and VLC reads the attribute `U1RI` as `URI`. An address that one of
them finds and a checker does not would send its viewer to a server of the publisher's
choice. So a playlist is valid only when it is written the one way they all read alike, and a
checker MUST refuse any other: it repairs nothing, and it does not pass over what it does not
know. Letters and digits are ASCII throughout.

1. **Text.** UTF-8 without a byte order mark. A line ends with LF or CRLF, and the last one
   may end with the file. No other control character (U+0000 to U+001F, U+007F to U+009F)
   and no U+2028 or U+2029 occurs, but a TAB may stand in a comment and in the title of an
   `#EXTINF`.
2. **Lines.** The first line is `#EXTM3U` and nothing else. Every other line is one of these:
   - empty, without even a space;
   - a comment: `#`, not followed by `EXT`, then any text that (4) allows;
   - a tag (3);
   - a content name listed in `files` and nothing else. A content name is 64 lowercase hex
     digits, `.` and one or more letters or digits.

   `#EXT` stands nowhere but at the start of a line.
3. **Tags.** `#EXT`, then any number of letters, digits, `-` and `_`, then the end of the
   line, or `:` and a value.
   - The value of `#EXTINF` is a decimal number (`2`, `2.002`), then nothing, or `,` and a
     title of any text that (4) allows. Its line ends with LF or CRLF, never with the file.
   - Any other value with a `=` or a `"` in it is an attribute list: `NAME=value`, with one
     `,` and nothing else between two of them, and nothing after the last. A name is one or
     more upper-case letters, digits and `-`. A value either stands in double quotes and has
     none inside, or is one or more letters, digits, `-`, `.` and `_`.
   - Any other value is plain text that (4) allows, at most 200 bytes of it: a reader that
     looks for an attribute at every place in it takes ever longer for a long one.
4. **Addresses.** Only the attribute `URI` names a file. A tag has at most one, and its value
   is a content name listed in `files`, in quotes or not. An attribute that is not `URI` but
   whose name, with its digits left out, ends in `URI` or `X-ASSET-LIST` (`SERVER-URI`,
   `X-ASSET-URI`, `U1RI`) makes a playlist invalid, whatever its value. No comment, title,
   attribute value or plain value contains `//`, `\`, or a `:` that stands right after a word
   and is followed by anything but a space or the end of the text. A word is a whole run of
   letters, digits, `+`, `-` and `.`, and it begins with a letter: `16:9`,
   `2026-09-21T14:13:20Z` and `Kill Bill: Vol. 1` are allowed, `https:host` is not.
5. **Playlists.** After a tag whose name begins with `EXT-X-STREAM-INF`, the next line is a
   content name, and the file it names has the role `playlist-master` or `playlist`. So has
   the file that `URI` names on a tag whose name contains `STREAM-INF` or begins with
   `EXT-X-MEDIA`.
6. **Init segment.** `#EXT-X-MAP` stands at most once in a playlist, and its `URI` names a file
   with the role `init`: a rendition has one init segment (§1). Of several, one reader would keep
   the first and another the last, and each would take the rendition for whole without the rest.

This refuses some HLS that is valid elsewhere: keys and other files that are not in `files`,
content steering, ad markers with lower-case names, an attribute list with spaces, a second
init segment after a discontinuity, a URL in a title or in the comment a packager signs its
work with (VLC and Kodi read some comments as tags of their own). A packager SHOULD write no
more than playback needs. `hashlist.json` has playlists that MUST be accepted (`playlists` and
`valid_playlists`), and `hashlist-invalid.json` ones that MUST be refused (`playlists`).

## 4. Verification (the "Blossom rule")

Every consumer verifies **sha256(bytes) == files[i].sha256** for each file before
*use or storage*. Any peer serving a mismatch is discarded for the session. After
this rule, transport is fully untrusted: seeders can withhold, never poison — exactly
Blossom's property.

A right hash shows that the bytes are the publisher's, not that they are harmless. So before
use or storage every consumer MUST also check a file with the role `playlist-master` or
`playlist` against §3, and MUST refuse a file of any other role that begins as a playlist
does: with `#EXTM3U`, and before it nothing but white space (Unicode's `White_Space`), control
characters and U+FEFF. Content is served under whatever extension is asked for (§6), so such a
file could be handed to a player as a playlist that no one has checked.
`hashlist-invalid.json` has some (`files`). The role is the one this hash list gives the file: a
consumer that holds the file already, from another video, checks it for this one all the same.

Two digests exist in the system and each has one job (**ADR 0006 (e)**):

- **sha256** — the signed, cross-transport trust anchor (this document);
- **BLAKE3** — iroh's wire addressing (NFX-06); verified on the wire by iroh itself,
  then re-anchored to sha256 on arrival.

## 5. Seeder duties

A seeder of a video MUST hold the hash list and every file it announces, MUST have
verified §4 against the manifest `root` before first serving, and MUST serve files
byte-identical to `files[]` entries. Partial seeders (NFX-03 `chunks` ≠ "all") MAY
serve a subset; the hash list is always served whole.

## 6. Origin (HTTPS) serving

An **origin** is an HTTPS base URL serving hash-addressed bytes under it: scheme, host,
port and path, any trailing `/` dropped, with no query, fragment or credentials, as a
beacon's `https` endpoint names one (NFX-03 §4) and as NFX-07 §4 pays one. So one host
may hold several origins, each under a path of its own, and one at a host's root has an
empty path. A network SHOULD have at least one, for manifest mirroring and as a
backstop when its peers are censored or shut down. A browser needs none to start: it can
take the hash list, playlists and init segments from peers (NFX-10 §§6.9–6.10). With
`<base>` the origin's base URL:

- `GET <base>/<sha256-hex>[.<ext>]` → file bytes. The extension is optional and ignored
  for lookup (as in BUD-01), so the content names of §3 (`<hex>.m4s`, `<hex>.mp4`,
  `<hex>.m3u8`) resolve directly. `Content-Type` per role (playlists
  `application/vnd.apple.mpegurl`, segments `video/iso.segment`, inits `video/mp4`);
  MUST support `HEAD`. Range support OPTIONAL (files are small).
- `GET <base>/<root-hex>` → the hash list itself.
- `GET <base>/<root-hex>/master.m3u8` → the master playlist (same bytes as its sha256
  address; convenience so players can be pointed at one URL).
- `GET <base>/<root-hex>/<sha256-hex>.<ext>` → the same bytes as
  `GET <base>/<sha256-hex>`, for any file listed in that root's hash list. This is what
  a player pointed at the convenience URL actually requests, because playlist URIs are
  relative (§3). Origins MAY answer `404` for hashes that the named hash list does not
  contain.
- CORS: origins MUST send `Access-Control-Allow-Origin: *` on hash-addressed GETs
  (the browser mesh depends on it).

### 6.1 Caching: content addresses are immutable

The bytes behind a content address never change, so every successful response to a
hash-addressed GET above MUST carry

```
Cache-Control: public, max-age=31536000, immutable
```

and MUST NOT vary on request headers. A CDN or any shared cache in front of an origin
is therefore always correct, and origins SHOULD use one. The rule has three limits:

- **Hash-addressed URLs carry no query string.** Clients MUST NOT add one, and origins
  MAY refuse one: each variant would be a separate year-long cache object, and the
  cache would stop shielding the origin.
- **Errors are not content.** `404`, `5xx` and any response that is not the file
  itself MUST carry `Cache-Control: no-store` (or `max-age` ≤ 60). A pull-through
  origin (§6.2) that lacks a file now will usually have it seconds later.
- **Paid bytes are not cacheable.** A response to a request that carries payment
  (NFX-07 §4 `X-NFX-Pay`), and every `402`, MUST carry `Cache-Control: private,
  no-store`. Paid serving and shared caching are mutually exclusive on a path: an
  origin behind a CDN serves those paths at price 0 (the ad mode of NFX-10 §4), or it
  serves licensed ciphertext (§6.3).
- **Verification still runs.** A cache changes where bytes come from, never whether
  they are checked. Clients verify §4 on bytes from a CDN exactly as on bytes from a
  peer.

### 6.2 Pull-through origin

An origin MAY be backed by the swarm instead of its own storage. On a miss, a
**pull-through origin** fetches the file as a normal watcher over any transport
(NFX-06, NFX-10, NFX-12). From M2 on, that includes paying seeders per NFX-07 out of
the operator's funds. It then serves the file over HTTPS and lets the CDN cache it.

- It MUST verify every file against §4, using a hash list it fetched by `root` from a
  manifest it verified (NFX-02 §4), **before** serving or storing it. It MUST NOT
  stream unverified bytes to a client. Behind a CDN, one poisoned response would
  otherwise be cached for a year under an `immutable` header.
- It serves only hashes that appear in hash lists it holds. It is not an open proxy
  for arbitrary sha256 values.
- It is an ordinary swarm peer (a seeder too, if its operator chooses). It holds no
  protocol privilege.

### 6.3 Licensed ciphertext is publicly cacheable

In licensed mode the stored bytes are ciphertext (NFX-08 §2) and the hash list
anchors ciphertext. An origin and any CDN MAY therefore cache and serve licensed
`init` and `segment` files publicly, at price 0 and without a license check: they are
useless without the key, and only the escrow mint releases the key (NFX-08 §4).
Playlists, the hash list and thumbs are cleartext in both modes. Selling access is the
mint's job, not the origin's.

An origin is Blossom-*shaped* (hash in path) but is an NFX role; a BUD-01 Blossom
server generalizes to an origin when its admin pins NFX-05 content.

## Changelog

- Draft 2026-09-16 — initial.
- Draft 2026-09-16 (review fixes): ciphertext-hash wording; "Recommendations" →
  "Playlists". Test-vector master playlist now sets `EXT-X-INDEPENDENT-SEGMENTS`
  (matches §1's SHOULD).
- Draft 2026-09-23 — wire token `nfx` (ADR 0008 §2). §6 (plan amendment 7): origins
  accept an optional extension and serve `/<root>/<sha256>.<ext>`, the path a player
  pointed at `/<root>/master.m3u8` actually requests (previously undefined, so
  playback from the convenience URL would 404); `immutable` caching with its limits
  (§6.1); the pull-through origin role (§6.2); public caching of licensed ciphertext
  (§6.3). §2: rendition ids unique with `meta` reserved, and a rendition's `playlist`
  must name a playlist file (implied before, now stated; `hashlist-invalid.json`).
- Draft 2026-09-23: renditions name distinct playlists with distinct sha256, because
  the web mesh maps streams to renditions by playlist content name (NFX-10 §2).
- Draft 2026-09-23: file names are unique within a hash list (licensed-mode associated
  data binds ciphertext to the name, NFX-08 §2).
- Draft 2026-09-23 (A2 `nfx-media`): the baseline codec is H.264 at High *or a subset*;
  `CODECS` comes from the stream, never from the requested profile.
- Draft 2026-09-23 (A2 pre-push audit): §3 every `URI` attribute counts and a tag with
  two is invalid (`hashlist-invalid.json` case `duplicate-uri-attribute`).
- Draft 2026-09-24 (M1 freeze candidate): AAC-LC is required when the source has audio
  (a silent video has none); §6.1 hash-addressed URLs carry no query string.
- **Frozen at M1, 2026-09-24** (sovtech). From here on, a behaviour change needs a
  `specver` bump (NFX-01 §4); only clarifications that change no behaviour are edited in
  place. Record: `docs/nfx/freeze-m1-candidate.md`.
- 2026-09-29 (clarification, no behaviour change; M2.0 twenty-ninth audit,
  `docs/nfx/reviews/2026-09-24-m2.0-twenty-ninth-audit.md`): §6 defines an origin as an
  HTTPS base URL and writes every path under it (`GET <base>/<sha256-hex>`), §2's
  canonical address with them, as NFX-03 §4 and NFX-07 §4 do. It said "an HTTPS host"
  and wrote the paths from the host's root, while NFX-03 §4 already had a beacon's
  `https` endpoint serve `GET <base>/<sha256>` under a base path, and the M1 player
  already fetched under one.
- **Returned to Draft, 2026-11-27** (the maintainer's decision, sovtech): no NFX document is
  frozen before nfx 0.10.0 (`README.md`, status model). This entry changes no rule. Until the
  document is frozen again, a change to it is an edit in place with a line in this changelog,
  and a regenerated vector where it touches one; the freeze gate of NFX-01 §4 does not apply
  to it until then.
- 2026-12-01 (ADR 0112): a browser needs no origin to start. §6 no longer says
  every network needs an origin for "browser genesis": a browser can take its start-up
  files from peers over NFX-10's file channel (§6.10), so a network SHOULD have an origin,
  for manifest mirroring and as a backstop, and is conformant without one (was: "Every
  network needs ≥1 (manifest mirroring, browser genesis, censored-shutdown backstop)"). §2
  names a peer beside an origin or a seeder as where a hash list may come from, trusted
  only because it hashes to `root` (was: "from any origin/seeder and MUST NOT be trusted
  from any other source"). §2 caps `renditions` at 32, so a file channel's `have` can name
  each by its index (was: no limit; no hash list made so far has more), and
  `hashlist-invalid.json` gains a 33-rendition case with the reference implementation; the
  schema says `maxItems` 32. §2 bounds a hash list at 16 MiB, the cap every reader already
  applied (the web player over HTTPS, nfx-node, NFX-12 §4), so a valid hash list reaches every
  reader, a peer included (was: no bound in this section). No other artifact, wire format or
  check changes: a hash list is still fetched by `root` and verified against it, wherever it
  comes from.
- 2026-12-28 — a playlist is valid only as the new §3.1 writes it (was: §3 alone, by which a
  checker had to find the addresses in any HLS text, and players find some that it does not).
  §2: a playlist's sha256 is listed under no other role. §4: every consumer also checks a
  playlist against §3, which only NFX-10 §6.10 said so far, and refuses a file of another role
  that begins as a playlist. Every playlist `nutflix-package` writes stays valid. New cases in
  `hashlist-invalid.json`, `files` among them, and `valid_playlists` in `hashlist.json`.
