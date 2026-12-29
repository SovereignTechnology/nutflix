# NFX-10 — Web transport profile

**Status: Draft (target freeze: M4)** · depends on NFX-02/03/05

Browsers can't speak QUIC-to-iroh, so the web player reaches the same segment economy
through WebRTC and plain HTTPS. The key design point: **the files are identical**
(NFX-05), so browser and native peers share one swarm economy with zero re-encoding.

## 1. Player stack

- **hls.js** on the master playlist (NFX-05 §§3,6 conventions; hash-named URIs).
- **p2p-media-loader** (v4, pinned in NFX-11 §4) as the WebRTC mesh layer. Two peer-source plug-ins, both
  conformant:
  1. **WebTorrent trackers** (wss) — fast, mature;
  2. **Nostr signaling** (§6) — no tracker: presence, offers and answers travel as
     ephemeral kind-25050 events through ordinary Nostr relays, offers and answers NIP-44
     encrypted. They never carry segment bytes.
- **Every segment is verified before use, whatever its source.** A player MUST check
  each segment, from a peer or over HTTPS, against the verified hash list (NFX-05 §4)
  before handing it to the media stack. With p2p-media-loader that means both
  `validateP2PSegment` and `validateHTTPSegment`: the library completes a segment only
  after its validator accepts it, and it drops a peer that sent a bad one. The start-up
  files (the hash list, playlists and init segments) are verified the same way, before the
  player uses one, whether they come over HTTPS or over the file channel (§6.10); none of
  them travels over p2p-media-loader's peer protocol.
- **Where a file comes from is the player's choice, and an origin is optional.** A page
  needs a video's start-up files (its hash list, master playlist, media playlists and init
  segments), then its segments. Peers supply both: start-up files over the file channel
  (§6.10), from peers met in the video's room (§6.9), which a page that holds only the
  signed manifest can derive, and segments over p2p-media-loader. A player MAY ask an
  origin first and peers for the rest (p2p-media-loader as published), or ask peers first
  and an origin only for a file no peer delivers in time (a *rescue*), or ask peers only,
  and then needs no origin at all. The choice changes nothing on the wire and no check: a
  file is verified the same way whoever sent it. A player that asks peers first fetches
  nothing from an origin in the background: a rescue is for the one file it is waiting
  for. A player that asks peers only plays while a peer that holds the files can be
  reached, and not otherwise (§6.8: there is no TURN); it SHOULD tell the viewer when it is
  waiting for a peer, and when the browser's WebRTC cannot reach any (it gathers no UDP
  candidate).
- **Finding trackers.** A page is configured with its network's tracker URLs, the same
  way it is configured with relays (NFX-04). A bridge's beacon `webrtc` endpoint (§2)
  names the trackers through which it can be reached.
- **Trackers admit only NFX swarms they can name.** A tracker SHOULD refuse any
  `info_hash` that is not the §2 infohash of a rendition it holds a verified hash list
  for, so it cannot be used as a general signalling service. It relays SDP only, never
  segment bytes. A deletion (NFX-02 §6) withdraws the hash lists of the revisions it
  covers: a tracker stops admitting a swarm, and a bridge leaves it, once no hash list it
  still holds names it. A swarm that a later revision, or another creator's video, still
  names stays open, and a bridge serves it with that revision's segments.
- **STUN, from the network itself; no TURN.** A browser learns its public UDP mapping (a
  server-reflexive candidate) only from the STUN servers in the page's `iceServers`, so a
  page that names none (the default) reaches peers only through the addresses they can
  dial. A page MAY name its network's own STUN servers there, the same way it names the
  network's relays and trackers, and SHOULD NOT name a third party's: the STUN server
  learns every viewer's address. TURN is not part of NFX: a TURN server carries every
  byte, which is the browser's equivalent of a relay in the data path. A pair that cannot
  connect directly falls back to a bridge or, where the player still asks origins, to
  HTTPS.
- **A seeder's beacon may name its STUN server.** A node that answers STUN Binding
  requests (RFC 8489; Binding only, no authentication) MAY announce it with an endpoint
  `{ "t": "stun", "addrs": ["<ip>:<port>", …] }`: 1 to 4 distinct addresses, each in
  canonical text form (an IPv4 address, or a bracketed RFC 5952 IPv6 address with no
  zone; an IPv4 address is never written inside IPv6), with a port that is not 0. A
  reader that implements it parses it strictly, as every known endpoint type (NFX-03
  §4), and one that does not skips it.
- **Levels a page offers.** The master playlist lists every rendition of the hash list, but a
  source may hold only some (NFX-03 §4). A page offers hls.js only the levels of renditions a
  source it can reach holds (NFX-03 §5): an origin's `https` endpoint names its renditions, a
  bridge's `webrtc` endpoint its swarms, and a peer's `have` on the file channel the
  renditions it holds whole and those it holds in part, which a page offers only as §6.10
  "Which levels" allows (before it restores the renditions it set aside, one held in part
  only when no allowed rendition held whole has verified; after the restore, one held in part
  once it verifies, whether or not one held whole has verified); an origin the page is
  configured with holds every rendition unless the page knows otherwise. A page that takes
  its files from peers first offers the renditions peers hold, each only once its media
  playlist and init have verified, and turns to its origins' only when no peer confirms one
  in time (§6.10). Levels map to renditions by playlist content name (§2). A page MAY narrow
  them further, to renditions of its choosing in its order of preference, but never to a
  level no source holds, whole or in part, and ABR then picks freely among the levels left: a
  rendition no source the page can reach holds would only fail. When it ranks renditions by
  how many seeders hold them (NFX-03 §5), it MAY count `iroh` tickets as well, since those
  seeders feed bridges and pull-through origins.
- **A STUN service announcement.** Whoever runs a STUN server as above (Binding only, no
  authentication) MAY announce it to the networks it serves without seeding anything, with
  an addressable event of kind **33478** (NFX-11 §1) signed by its own key:

  ```json
  { "kind": 33478, "pubkey": "<operator key>", "content": "",
    "tags": [ ["d", "<server ip>:<port>"], ["n", "nfx:mainnet:1"], ["n", "nfx:testnet:1"],
              ["expiration", "<created_at + 86400>"] ] }
  ```

  A reader accepts one only if: its NIP-01 id and signature verify; it has exactly one
  `d`, the server's `ip:port` in the canonical form of the `stun` endpoint (above), whose
  address is global unicast (below); 1 to 8 `n` tags, distinct, each a namespace (NFX-01
  §2); exactly one `expiration`, a plain decimal with `created_at < expiration ≤
  created_at + 86400` and later than now; a `created_at` at most 15 min ahead of now (so
  `expiration` is at most 24 h ahead, give or take that skew); and empty content. It
  ignores tags it does not know, and lists an announcement only under a network an `n` names.
  A sender signs it with `expiration` = `created_at` + 86400 and signs a new one every 12 h,
  so one is always live; being addressable, the newer replaces the older for that key and
  server. On stop it withdraws nothing: the last one expires within 24 h. General relays
  carry it as is; a scoped relay only if its NIP-11 `nfx.kinds` lists 33478 (NFX-04 §§1, 3,
  as amended 2026-11-19). `stun-announcement.json` pins the checks. Announcements are a
  directory: an operator or a person reads them to choose STUN servers to configure. A
  client never uses an announced server on its own, neither by the rules below nor by the
  fallback.
- **Global unicast**, for this section: an IPv4 address in none of 0/8, 10/8, 100.64/10,
  127/8, 169.254/16, 172.16/12, 192.0.0/24, 192.168/16, 198.18/15, 224/4 and 240/4 (the
  broadcast address included), nor in the documentation blocks 192.0.2.0/24,
  198.51.100.0/24 and 203.0.113.0/24 (RFC 5737); an IPv6 address in 2000::/3 and not in the
  documentation blocks 2001:db8::/32 (RFC 3849) and 3fff::/20 (RFC 9637). The first point a
  client at its own network; the documentation blocks route nowhere. A beacon whose `stun`
  endpoint names a documentation address is still a valid beacon (the endpoint's rule above
  is its form, not its reach); only the selection below refuses the address.
- **STUN at the relays a client signals through.** A relay whose own host answers STUN
  Binding requests (as above) MAY say so in its NIP-11 document, with `nfx.stun_port` (NFX-04
  §3, as amended 2026-11-24). A client SHOULD use it for each relay it signals through (§6:
  the relays it sends and reads kind-25050 events on, in the order it is configured with
  them), if that relay's NIP-11 `nfx.kinds` lists 25050 and its `nfx.stun_port` is an
  integer from 1024 to 65535: the STUN server `stun:<host>:<stun_port>`, one per relay.
  `<host>` is the host of the relay's URL as it is (`wss://<host>[:<port>][/<path>]`); the
  URL's port and path are the relay's, not the STUN server's. The relay already sees the
  client's IP address on its WebSocket, so its STUN server learns only the UDP port the
  client is mapped to, and when. `relay-stun.json` pins the rule.
  - A host that is an IP address must be global unicast (above). `localhost`, and a name
    under `.localhost`, name no server: they are loopback (RFC 6761). A native client
    resolves any other host name, and asks the server only if every address the name
    resolves to is global unicast. A browser cannot see what a name resolves to, and need
    not: it has already connected to that name for the relay.
  - A client that reaches a relay through a proxy, a VPN or Tor, which hides its address
    from the relay, SHOULD NOT use that relay's STUN server: the request would go around the
    proxy and tell the relay the address it hides. A page cannot tell whether the browser
    uses one, so a page whose users may does not use its relays' STUN servers, or lets its
    user turn them off.
  - A client reads a relay's NIP-11 document (NIP-11: a `GET` of the relay's URL with
    `https` for `wss` and `http` for `ws`, and `Accept: application/nostr+json`) at most
    once a session, and never waits for it to start playing: until the document has come, it
    asks no STUN server of that relay. A document it cannot fetch or parse, or one with no
    `nfx` object, names no server.
- **Using STUN servers named over Nostr.** A client, a page or a native peer, SHOULD use
  the STUN servers the creator of the video it plays or serves names, beside its own and its
  relays': those in the `stun` endpoint of a live, verified beacon of that video signed by
  its creator. That is a beacon whose signer is the creator its `a` tag names, which is the
  author of the manifest. It picks its STUN servers by these rules, which `stun-select.json`
  and `relay-stun.json` pin:
  1. its own servers first (a page's own `iceServers`, a node's configured ones), each once;
  2. then its relays' servers (above), in the order of its relays, each once;
  3. then the servers the creator's beacons name, in the order heard, each once, if the
     address is global unicast (above: never a private, loopback, link-local, shared or
     documentation address), the port is 1024 or above, and the server is not one it took
     already;
  4. no other server named over Nostr. Not one a beacon signed by another key names, however
     many keys name it: keys are free, so a count of keys proves nothing. Not one a STUN
     service announcement names, whoever signed it. A seeder's server is reached only through
     the fallback below;
  5. at most 4 STUN servers in all. Two servers are one when their `stun:` URLs are the
     same: a relay's server that is also one of the client's own is taken once, as its own.

  A creator whose node signs its beacons with a key other than the creator key names no
  server by rule 3: its servers are reached only through the fallback.
- **A fallback when a client's STUN fails.** A client that got no mapping from any server it
  asks (no server-reflexive candidate when gathering finished; for a native client, none
  after its attempts) MAY also ask, for the connection to one peer, a STUN server named by a
  seeder. A client that asks no server at all has no mapping once gathering ends, so this
  applies to it as well. It asks one only if all of this holds:
  1. a live, verified beacon of the video this connection is for names the server in its
     `stun` endpoint. A STUN service announcement never qualifies;
  2. the client is **already signaling with that seeder**. A session key is deliberately
     not linked to the key that signs a beacon (§6.4), so the test is by address: the
     server's IP address is among the candidates of an SDP this peer has sent the client,
     which its ICE agent checks anyway. A beacon's server at any other address is not asked;
  3. the address is global unicast (above) and its port is 1024 or above, so a beacon cannot
     aim a client at a well-known service;
  4. one server per seeder, and at most 4 STUN servers in all, those it asks already
     included.

  What that server reports is used for that peer's connection only. A client that offers
  learns the peer's addresses from its answer, so the fallback applies from its next attempt
  with that peer. The test shows where the request goes, not who signed the beacon: a peer
  can copy a seeder's address into its SDP, but it could already make the client's ICE
  agent send checks there. A seeder whose STUN server is at another address than its
  candidates is not reached this way. `stun-select.json` pins the rule (`fallback`).
- **The abuse bound.** Whatever beacons, announcements and relays' NIP-11 documents say,
  they never make a client contact more than 4 STUN servers, the fallback's included, an IP
  address they name that is not global unicast, or any port below 1024: a beacon from
  anywhere must not point viewers at their own network or at a well-known service. Only two
  keys can add a server: the creator's, for every client of its video, and a seeder's, for
  a client already signaling with it at that server's address. A relay can add one server,
  at the host of its own URL, and only for a client that signals through it. A native client
  checks the addresses that host's name resolves to; a browser cannot, but it has already
  connected to that name. A native client
  that offers a server-reflexive candidate (§6) offers a mapping reported by a server named
  over Nostr, or by a relay's, only if that mapping is global unicast, so a lying server adds
  at most one candidate that fails (ICE tries every pair), never a private address for peers
  to check. A STUN server cannot touch the video either: it never sees the SDP, which carries
  the DTLS fingerprints that authenticate each peer.
- **Privacy.** A STUN server moves no bytes of video, but it learns each client's IP address
  and when it gathers, as a tracker does. So a client's address goes only to its own STUN
  servers, to the relays it signals through, which see it on their WebSockets already, to
  the servers the creator of the video it chose names, and, through the fallback, to a
  server at the address of a seeder it already signals with. A relay's STUN server adds the
  client's UDP port, and when it gathers, to what the relay knew. A client that must not tell
  the creator's servers who watches uses only its own; one that hides its address from its
  relays does not use theirs (above). An announcement ties the server's address to its
  operator's key, publicly, and makes no client ask it. The fallback tells no new address
  about the client: it asks only an IP address the peer it is connecting to already gave
  its ICE agent to check.

## 2. Swarms and bridges

**One swarm per rendition.** A browser-mesh swarm carries exactly one rendition of one
video:

```
stream swarm ID  = "nfx/1/web/" + namespace + ":" + video-id + "/" + rendition-id
tracker infohash = base64( sha1( utf8(stream swarm ID) )[0..15] )
```

- `rendition-id` is the hash list's `renditions[].id` (NFX-05 §2).
- `base64` is the standard alphabet of RFC 4648 §4. Fifteen bytes encode to exactly 20
  characters, so there is no padding. The tracker infohash is that 20-character ASCII
  string, not a hex digest. It is exactly what the pinned p2p-media-loader v4 announces
  for a custom stream swarm ID (`computeInfoHash`, NFX-11 §4). A native bridge
  reproduces it with any sha1 and base64 library.
- **Mapping a player stream to its rendition.** Use the stream's playlist URL. Its last
  path element is `<sha256>.m3u8`, which names exactly one `files` entry of role
  `playlist`, and exactly one rendition lists that file as its `playlist` (NFX-05 §2).
  The mapping never uses bitrate or resolution. A stream that maps to no rendition
  joins no swarm and its segments are fetched over HTTPS only, so a page with no origin
  does not offer it.
- Why per rendition: mesh peers trade segments of the stream they are playing, so one
  swarm across renditions would pair peers with nothing to trade. p2p-media-loader also
  refuses two streams with one ID.

A **bridge seeder** is an NFX node that speaks iroh (NFX-06) *and* WebRTC. It is the
only required coupling between the native and web meshes. Bridges appear in beacons
with an extra endpoint:

```json
{ "t": "webrtc", "tracker_urls": ["wss://…"], "renditions": ["720p", "360p"] }
```

`renditions` lists the rendition ids whose swarms the bridge joins. Absent means every
rendition in the hash list. A bridge that holds only some renditions lists them and joins
no other swarm. Swarm IDs and infohashes are always derived and never
carried. Native↔web chunk accounting happens on the bridge's own books: it acts as a
normal seeder upstream and a normal p2p-media-loader peer downstream.

- **Segment identity on the wire.** p2p-media-loader names a segment by a number: for
  VOD (`#EXT-X-ENDLIST`) it is the segment's 0-based position in its rendition playlist,
  not the media sequence number. A bridge maps that position to the playlist's content
  name and serves the file with that sha256. Init segments are never requested.
- **A bridge serves only verified bytes**: files it holds, checked against the hash
  list. It has no need to take bytes from browsers. If it does, they are verified like
  any peer's.
- **Protocol versions.** The stream swarm ID does not carry p2p-media-loader's peer
  protocol version. An incompatible future peer protocol therefore needs a new NFX swarm
  ID version (`nfx/2/web/…`), not a change to this one.
- **A page that keeps** (§7) announces in a swarm the segments it holds in memory for the
  play, and the stored segments of a rendition it holds whole (NFX-18 §1). It MUST NOT
  announce the stored segments of a filling rendition, and MAY serve any stored segment a
  peer asks for. It joins the swarm of a rendition it does not play only when it holds that
  rendition whole (NFX-18 §4).

## 3. Payments in the browser

A page pays from the user's NIP-60 wallet, encrypted to the user's key on the user's
relays, since proofs are never kept in browser storage (§3.2), and what it earns goes
there too. Other clients may pay from that wallet at the same time: the user's other
pages, sites and devices. A page's **partition** is the browser storage, with its Web
Locks, that it shares with other pages: that of one web origin (scheme, host and port)
in one browser profile, or, for a player embedded in another site's page, that of its
web origin under that site; a private browsing session has its own. What this section
says of a page holds for a worker it pays or earns from. Whether a page pays an origin
(§3.1) or a peer (§3.2), or earns from a peer (§3.2):

- **Its proofs are its own.** A page pays only with proofs of its own, as NFX-07 §3a
  says every client of a shared wallet does: proofs fresh from a swap it made for that
  payment (NUT-03), set aside in its record (below). It keeps no proofs between
  payments, so that is one swap per payment, and the swap's input fees (NUT-02) are the
  page's.
- **Every payment has a record, written before its swaps.** A payment a page makes or
  earns has a **record** in two parts:
  - its *secret part*, in the wallet, encrypted to the user's key as the wallet's token
    events are: the inputs of the payment's first swap (the swap that makes the
    payment's proofs, or, for a payment earned, the one that claims them), and a NUT-13
    seed drawn at random for the record. Every swap of the record derives its outputs
    from that seed (NFX-07 §3a). It names the page's partition (a random id kept in its
    storage), and only a page of that partition acts on it: it is no NIP-60 token event,
    so no client pays from it, and every other client, browser or not, leaves it alone.
    The id is made once, by the first page of the partition to pay or earn, before it
    makes any record: holding the Web Lock under which the partition's standings are
    changed (below), it reads the id from the partition's storage and, only if none is
    there, draws one at random and writes it. So pages that open together make one id,
    and every later page reads it;
  - its *plain part*, in the partition's storage, holding nothing that can spend: the
    payee or payer; the payment's **sending time**, by which the page sends the payment,
    if at all; the relays that accepted the secret part; the keyset and counters each
    swap's outputs use, none used twice; for a reclaim, which outputs are its inputs;
    which outputs are the payment's; and what each swap and the payment came to.

  A page sends a swap only once both parts name it: the secret part accepted by one of
  the wallet's relays, which the plain part names, and the swap written into the plain
  part. A retry of a swap reuses its outputs (NUT-19). The page notes what a swap came
  to in the plain part before it acts on it, so it sends a payment only once the
  payment's first swap is noted done. NFX-07's 180 s wait for an unanswered payment is
  counted from the sending time. What a record's swaps make stays in the record until
  the page writes it into the wallet: a swap's change, proofs a reclaim takes back and a
  payment earned as soon as the swap that made them is done, and a payment's own proofs
  only if the payment ends unsent. A payment made ends served or acked, settled by a
  quote, unsent, or with its reclaim ended; a payment earned, once its swap's outcome is
  learnt. A first swap that made nothing, because another client spent one of its inputs
  first, made no payment: the payment ends unsent, and no payee is judged by it. Beyond
  this, the record's form is the page's own.

  This rule is open mode's (NFX-07), where every request of a page that moves value at
  a mint is a swap (NUT-03). In licensed mode a page that pays or earns makes two that
  move value and are no swaps: the licence purchase (`POST /v1/nfx/license`, §3.3,
  NFX-08 §4) and an earning page's `redeem` (`POST /v1/nfx/redeem`, §3.2, NFX-09 §2).
  Their records are specified with licensed mode (NFX-08, NFX-09), not here.
- **One page acts on a record at a time.** Each record has a Web Lock of its own, named
  by the record. The page that makes a record takes its lock before anything names the
  record, and holds it until the record ends: its payment ended, what it came to in the
  partition's standing (below) for a payment made, and what it holds unspent in the
  wallet. A page acts on a record (sends its swaps or its payment, waits for an answer
  or a body, reclaims, learns what a swap did, or notes what it came to) only while it
  holds that lock. The browser frees a page's locks when the page closes, and when it
  unloads the page into a back/forward cache, kept there or not (Web Locks §2.6: locks
  end with the unloading of their document). So a page put in that cache has closed,
  for this section, from the `pagehide` that puts it there: it acts on no record from
  then on, and another page may take its records up. Shown again, it holds none of the
  locks it held, whatever the browser did with them. It first lets go of every lock it
  held, in case the browser kept one, since a request for a lock the page still holds
  would wait behind the page's own hold; then it asks for each lock anew, and under a
  lock so taken it reads both parts of the record again before it acts, as a page
  taking the record up does (below). A page frozen in a background tab is not unloaded:
  it holds its locks until it resumes or is discarded, and its payments wait with it. A
  page that cannot take Web Locks (outside a secure context) pays and earns nothing.
  Every page of the partition that pays or earns asks for the lock of each record not
  yet ended that it does not hold, so it takes the record up once the holder has closed,
  and only then. That page reads both parts again under the lock, the secret part from
  the relays that accepted it, and then:
  - a record whose plain part names no relay that accepted its secret part sent no
    swap: it ends with nothing;
  - otherwise it learns what each swap of the record did as NFX-07 says for that swap
    (§3 for a payment earned; §3a's reclaims for a payment made, its first swap too):
    it reads the swap's inputs (NUT-07) and restores its outputs (NUT-09), and calls no
    proof spent before that restore. A swap of a payment made whose outcome stays
    unknown is sent again, with the same outputs;
  - a payment made whose first swap was not noted done was never sent: once that swap
    is decided, what it made goes into the wallet, and the record ends with no payment.
    One whose first swap was noted done, and that has not ended, goes on as NFX-07
    says for what its record notes: refused, it is reclaimed; with no answer noted, it
    is in flight from its sending time, and reclaimed 180 s after it;
  - it writes into the wallet every output of the record's swaps that is unspent and not
    in the wallet already, a payment's own proofs only if the payment ends unsent, and,
    for a payment made, its first swap's inputs that are unspent and no longer in the
    wallet. A payment earned's inputs are the payer's: they reach the wallet only
    through the swap that claims them.

  Until a page can read the secret part, the record is incomplete, as a reclaim the mint
  cannot serve yet is. A page notes a record's end, and what it came to in the standing,
  in one transaction of the partition's storage, so it counts once. Once a record has
  ended, its secret part may be deleted (NIP-09).
- **A partition never opened again loses what its records hold.** A record that no page
  takes up again (its partition's storage cleared by the user or the browser, its site
  never visited again, or its secret part lost by every relay that accepted it) is no
  page's, and what it holds is lost: a payment in flight, and what a swap made that its
  page closed before writing into the wallet (a swap's change, proofs a reclaim took
  back, a payment earned). That is at most the value of its first swap's inputs for each
  such record. NFX-07 keeps one payment in flight to a payee at a time, so a partition
  loses at most one payment per payee it was paying, and the rest only from swaps whose
  pages closed before writing it. A stated concession. A page SHOULD ask that its
  partition's storage persist (`navigator.storage.persist()`), so the browser does not
  clear it to free space.
- **Its standings are its partition's.** NFX-07's client, §3a's watcher and §4's client
  alike, is the page's partition. Its pages keep its standings (§3a's per seeder, §4's
  per origin) in its storage, since they hold no proofs, and change them only under a
  Web Lock, so a stop, a try used or a back-off holds for them all, and one payment is
  in flight to a payee among them all, named by its record. A page holding that lock
  waits for no other lock. Two partitions are two clients, though they pay from one
  wallet, as two devices are: each keeps standings of its own, and storage cleared makes
  a new partition. So a lying payee takes one payment per name (a seeder's identity, an
  origin's base URL) from each partition that pays it (each web origin, browser
  profile, device and private session, and again after storage is cleared), each with
  its own payment in flight to it: a new partition gains it what a new name does
  (NFX-07 §3a, §4). A stated concession.
- **A closed page's payments to a seeder are settled by no quote.** A page's mesh
  identity (§3.2) is its own, since two pages cannot share one at a tracker, and so are
  its ledgers, which NFX-07 §3a keeps as long as the identity: a quote settles only
  payments made under it. So a payment that awaits a quote (NFX-07 §3a) when its page
  closes, or that a reclaim after it closes finds spent, awaits one no page can get, and
  the partition pays that seeder nothing more, as it pays an origin nothing more that
  kept a closed page's payment (§3.1). A stated concession, the cost of the one-payment
  bound.
  Credit is the ledger's too: a seeder that refuses everything takes at most half a
  page's window ceiling for each video (NFX-07 §3a) from each page, a new page's identity
  holding none of an earlier one's.

### 3.1 HTTPS

When fetching from a paying origin or HTTPS seeder, the player pays as NFX-07 §4 says,
every client rule of it included, as the page's partition (§3). Each rule's form in a
browser is below: the request, the origin's answers, the load and its wait, and what
the page cannot see.

- **The request.** A paid request is a `fetch` of `<base>/<sha256>` over HTTPS (NFX-07
  §4), whichever of NFX-05 §6's paths the player asked for, with `X-NFX-Pay`,
  `mode: "cors"`, `redirect: "manual"`, `credentials: "omit"` and `cache: "no-store"`,
  and no other header a preflight would have to allow (a CORS-safelisted one, such as
  `Accept`, may go). So the token goes (under `no-cors` the browser drops the header
  unsent), and the preflight asks only for what NFX-07 §4's origin allows; no redirect
  is followed, and one shows as such (an `opaqueredirect` answer: a refusal, NFX-07 §4);
  no cookie goes, so `Access-Control-Allow-Origin: *` admits it; and no copy in the HTTP
  cache answers it or adds a conditional header. A service worker of the page's passes a
  request carrying `X-NFX-Pay` to the network untouched, so no copy it holds answers one
  either. It is never an `XMLHttpRequest`, which follows a redirect with the request's
  headers, the token included: whatever loads the file (hls.js, p2p-media-loader), a
  paid load goes through a loader that makes such a `fetch`.
- **What the origin sends.** A cross-origin paid request is preceded by a CORS
  preflight, which the browser passes only on a `2xx`, and a `402`'s `X-NFX-Price` and
  `X-NFX-Mints` are readable only if exposed. A browser can pay only an origin that
  sends what NFX-07 §4 says an origin serving browsers SHOULD.
- **The load and its wait.** NFX-07 §4's client waits 180 s from sending for a final
  status and for a `200`'s whole body, so nothing but the page's own end stops a paid
  `fetch` before it ends or 180 s after its sending time (§3). No loader timeout applies
  to it (hls.js's load policies, p2p-media-loader's `httpNotReceivingBytesTimeoutMs`). A
  load the player drops (a seek, a level or ABR switch, its `destroy`) leaves it
  running, detached: the page still reads and verifies its body, which decides whether
  it was served, then keeps the file or drops it. It fetches the whole file, never the
  rest of one loaded in part (as p2p-media-loader does, with `Range`). While it runs,
  and while its reclaim does, no load from that origin is a paid request: a loader's
  retry, or a second load at once (p2p-media-loader's `simultaneousHttpDownloads`,
  hls.js's main and audio streams), waits, fails, or goes to another source. A page
  that closes or navigates away stops waiting: a payment the origin had swapped is then
  lost, and the partition pays that origin nothing more (NFX-07 §4's stated
  concession); the reclaim falls to another page of the partition (§3).
- **What the page cannot see.** It cannot see when the browser sends the `GET`, which
  may be later than its `fetch`: after the preflight, or once a connection to the
  origin is free. The page calls `fetch` by the sending time its record names (§3) and
  counts NFX-07 §4's 180 s from that time; a `GET` the browser sends later is a request
  that comes late (NFX-07 §4's stated concession). A `fetch` that fails before a status
  (a network error, which is also how a failed preflight, a redirect under
  `redirect: "error"` and an answer without `Access-Control-Allow-Origin` look) is a
  paid request with no final status: the page reclaims 180 s after its sending time, as
  NFX-07 §4 says, never sooner. A `200` whose body stream fails is a `200` cut short
  (NFX-07 §4). A browser may send a `GET` again by itself when its connection failed
  early; the copy carries the same token, so it takes no second payment, and its answer
  is the request's. A `402` whose price or mints the page cannot read names none
  (NFX-07 §4).

### 3.2 Paid browser mesh (M2)

Browser peers earn sats for serving other browsers. There is one rule set for the
mesh, and it is NFX-07's:

- **Messages.** The pay/1 messages of NFX-07 §2 (`hello`, `quote`, `pay`, `ack`,
  `rej`, `refuse`), byte-identical JSON, travel on the WebRTC data channel
  p2p-media-loader already holds open between two peers. A peer opens a pay session per
  remote peer and video it watches, as on iroh, and NFX-07 §3 allows several open at once
  on one account, up to the per-peer cap. The channel meets NFX-07 §2's delivery rule:
  a message unacknowledged for 60 s closes it. A browser↔bridge link is the same (§2).
- **Unit and window.** The mesh accounts in **chunks, where one chunk is one NFX-05
  file**. That is a whole segment or init, never a WebRTC message fragment. `quote.window`
  is the number of chunks a peer will upload unpaid, default 8 (about 16 s of video at
  2 s segments). As on iroh (NFX-07 §3), every upload request counts as one chunk when
  it is admitted, whole or aborted, and the payer pays for every chunk it requested
  and was not refused. Counting only whole deliveries would let a peer abort each
  transfer at 99% and never owe anything. An uploader serves under NFX-07 §3's service
  limit: `window` per account, and a global cap per `debt_ttl`. A refused upload request
  is answered with pay/1 `refuse` on the data channel, so the requester can tell it from
  an aborted transfer.
- **Identity.** A mesh peer's id is self-chosen, so a ban on the mesh holds only until
  the peer takes a new id. The global cap is what bounds an uploader's loss here, as on
  every transport (NFX-07 §3).
  Licensed videos add the proof lock of NFX-08 §4.
- **Upload gate.** Upstream p2p-media-loader v4 (Apache-2.0) has no hook that can
  approve or refuse an individual upload request, and no application message channel
  on its data channel. A paid-mesh peer therefore runs a maintained fork of v4 that
  adds (a) a per-request upload gate driven by the pay/1 session state and (b) pay/1
  framing on the existing data channel. The fork changes no segment bytes and no
  tracker protocol, so it interoperates with upstream peers as a free peer.
- **Free peers coexist.** A peer without the fork, or one that is not charging,
  serves and fetches for free (the M1 mesh). A paid peer MUST NOT upload beyond
  `window` to a peer that does not speak pay/1, unless it has chosen to serve free.
- **Earnings.** Ecash a browser earns is written through to the user's NIP-60 wallet
  (encrypted to the user's key, on the user's relays) as soon as the swap that claims it
  is done (an ack follows that swap, NFX-07 §3), and in licensed mode after `redeem`
  (NFX-09). Proofs MUST NOT be persisted in any browser storage (`localStorage`,
  IndexedDB, Cache API, cookies). A payment earned has a record, written before its
  swap (§3), so what a closed tab earned and had not written through is its
  partition's to write, and lost only with a partition never opened again (§3). An
  earning page's swaps derive their outputs from their records' seeds, so their late
  outcomes (NFX-07 §3) are learnt, by that page or, once it closes, by another page of
  its partition.

### 3.3 Licensed mode

One `POST /v1/nfx/license` (NFX-08) per video per session; key kept in a Web Worker /
module scope only, never `localStorage`. The purchase moves value and is no swap, so §3's
record rule, which is open mode's, does not cover it (§3).

## 4. Product mapping

- "Ads mode" / free browsing = open manifests with `price_hint: 0` served by
  origins; the website is then a normal L1+L2 client with an origin of its own.
  For a licensed video the site operator buys the key once (NFX-08 §4) and its CDN
  caches the ciphertext (NFX-05 §6.3). The creator is paid `key_price`, funded by the
  ads.
- The website is an ordinary privileged participant: origin fleet + indexer +
  (optionally) operator of public scoped relays. No protocol privileges exist.

## 5. Non-goals

Browser-side iroh emulation, torrent protocol bridging, Subresource-Integrity CSP
policy of specific deployments (deployment concern), and anything that changes the
NFX-05 byte formats.

## 6. Signaling over Nostr

Mesh peers MAY find each other, and exchange their WebRTC offers and answers, through
ordinary Nostr relays instead of trackers. Nothing of NFX's own is in the path: no
tracker, no TURN, no relay plugin. Any relay that carries ephemeral events (NIP-01) will
do. A scoped relay (NFX-04 §1) refuses kind 25050 unless it lists 25050 in its NIP-11
`nfx.kinds` (NFX-04 §§1, 3, as amended 2026-11-18), so a page names general relays for
signaling, and may name scoped relays that list it beside them. Such a relay checks what a
reader checks without a session (§6.5 steps 1–3 and 5, against the event's own `P`) and
carries the events as ephemerals; it cannot tell which network or video a room is. Once two
peers hold each other's complete SDP, ICE runs its connectivity checks from both ends, which
is the hole punch; STUN (§1) gives each its public mapping. (A native peer behind a DNAT,
whose public address STUN cannot give it, may offer that address as a host candidate and
take what arrives as sent to it, as a bridge does; nothing on the wire changes.)

The wire is **signaling-compatible with the NIP-DC draft §§2, 4–6** (nostr4j's
`NIP-DC.md`, 2026-11-02, commit `3a9def15`): its kind, tags, room proof, presence, offer
and answer. **It is not a NIP-DC implementation.** NFX does not adopt NIP-DC's data plane
(the payload envelope, `version: dc4` and its routing, TURN kind 25051): a connection's
first data channel carries p2p-media-loader's peer protocol, as it does with trackers
(§§1–2), and a second, the file channel, carries a video's start-up files (§6.10).

### 6.1 Rooms

One room per stream swarm (§2), and one per video, its **video room** (§6.9), whose key
pair is derived the same way from the video room ID. A stream swarm's room key pair:

```
h_0         = sha256( utf8("nfx/1/web/room") || 0x00 || utf8(stream swarm ID) )
h_(i+1)     = sha256( h_i )
room secret = the first h_i that is a secp256k1 secret key (0 < h_i < n, big-endian)
room key    = the BIP-340 x-only public key of the room secret, 64 lowercase hex: `P`
```

- An `h_0` out of range has a probability of about 2^-128, so no swarm ID is known that
  needs a rehash. `mesh-signal.json` pins the derivation for real swarm IDs and the rehash
  step from forced out-of-range values.
- **A room key is not access control.** The stream swarm ID is public to anyone who has
  the manifest and its hash list, and the video room ID to anyone who has the manifest, so
  anyone who can play the video can derive its rooms, join them and sign their room
  proofs. What the room key buys is narrower:
  - relays and passers-by see a room key, not the video's name. Anyone with the catalog
    can derive every video's and every rendition's room key and map it back;
  - the room proof (§6.3) makes every event prove knowledge of the room secret, so blind
    spam from anyone who never derived it is dropped before any work but a signature check.

### 6.2 Events

Every event is kind **25050** (ephemeral). `t` tells the four types apart:

```json
{ "kind": 25050, "pubkey": "<session key>", "content": "",
  "tags": [ ["t", "connect"], ["P", "<room key>"], ["d", "<session id>"],
            ["i", "nfx-mesh/1"], ["y", "nfx"],
            ["expiration", "<created_at + 90>"],
            ["roomproof", "<id>", "<sig>"] ] }
```

| `t` | content | tags beyond `t`, `P`, `d`, `i`, `y` and `roomproof` |
|---|---|---|
| `connect` | `""` | `expiration`: `created_at` + at most 90 (senders use 90) |
| `disconnect` | `""` | none |
| `offer` | NIP-44 v2 of the SDP offer | `p`: the receiver's session key |
| `answer` | NIP-44 v2 of the SDP answer | `p`: the receiver's session key; `e`: the offer's event id |

- `pubkey` is the sender's **session key** (§6.4) and `d` its **session id**: 16 random
  bytes, 32 lowercase hex, fixed for the session.
- `i` is the protocol identifier, exactly `nfx-mesh/1`; `y` is the application, `nfx`.
- Offer and answer content is **NIP-44 v2**, from the sender's session key to the
  receiver's (the `p`), of the complete SDP text (`RTCSessionDescription.sdp`, first line
  `v=0`). Peers send one SDP that carries the candidates they gathered. They wait for ICE
  gathering to finish, at most 5 s, and MAY stop 300 ms after the first server-reflexive
  candidate: the mapping is known then, other servers' answers to the same probe arrive
  within a round trip of it, and one STUN server that never answers no longer holds every
  connection for the whole 5 s. A native client MAY gather once and put the same candidates
  in every SDP. NIP-DC's `route` (trickle candidates) is not sent in `nfx-mesh/1`, and
  readers ignore it. The content is at most **32768 bytes**.
- Tags are written in the order shown; readers do not depend on order, and ignore tags
  they do not know.

### 6.3 Room proof

Every event carries `["roomproof", "<id>", "<sig>"]`, NIP-DC §2:

```
id  = sha256( JSON([0, P, created_at, 25050, pubkey, challenge, ""]) )
sig = BIP-340 signature by the room secret over the 32 bytes of id
```

`JSON` is NIP-01's serialization of event ids: no whitespace, NIP-01 string escaping.
`challenge` is a string, itself the `JSON` of:

- for `connect` and `disconnect`:
  `["nip-dc-presence-v1", t, P, d, i, y, version, expiration, content]`, each the first
  value of that tag, or `""` if absent (`nfx-mesh/1` sends no `version`, and a
  `disconnect` no `expiration`);
- for `offer` and `answer`: `[p, content]`.

The proof binds the room, the time, the sender, the receiver and the ciphertext; the
event's own signature (NIP-01) binds everything else.

### 6.4 Sessions

- A session key is a fresh random secp256k1 key for each page session (each `open()` in
  the reference library), never a user's identity key and never stored. One session key
  and one session id serve every room of the session.
- A page that seeds kept videos (§7.4) uses one more session key, and session id, for each
  kept video it seeds, made the same way. It MUST NOT seed two kept videos under one key,
  nor seed under the key of a session that plays: a watcher's key is used to watch, and a
  seeder's to serve (NFX-18 §4).
- **Sign every event when it is sent** (`created_at` = now). Stock relays refuse
  ephemeral events older than about 60 s (strfry's default), so a signed event is never
  queued or replayed.
- A session publishes to, and subscribes on, every relay it is configured with, and takes
  each event once (by event id), whichever relays deliver it.

### 6.5 Reading

A session subscribes to each of its rooms with
`{"kinds": [25050], "#P": ["<room key>"], "since": <now - 60>}`, and for each event:

1. **Not ours: ignore it**, without error and before any cryptography, if it has no `i`
   tag, more than one, or one other than `nfx-mesh/1`. Other applications use kind
   25050 (NIP-DC under other protocol identifiers; hashtree, with another shape). Ignore
   a `t` other than the four, `route` included.
2. **Drop it** if a tag of its type is missing, repeated or malformed: `P` other than the
   room's, `y` other than `nfx`, `d` not 32 lowercase hex, `p` or `e` not 64 lowercase
   hex, `p` on presence, `expiration` on anything but `connect`, `e` on an offer, a
   presence's content not empty, or an offer's or answer's content empty, over 32768
   bytes, or starting with `#` (a NIP-44 version this profile does not use).
3. **Freshness**: drop it if `created_at` is before now − 60 or after now + 30. A
   `connect` needs exactly one `expiration`, a plain decimal with
   `created_at < expiration ≤ created_at + 90`; drop it once `expiration ≤ now`.
4. **Directed events** whose `p` is not this session's key are ignored here, before the
   signature, the room proof or any decryption.
5. Verify the event (NIP-01 id and signature) and its room proof (§6.3) against `P`.
6. Decrypt an offer or answer (NIP-44 v2, MAC first) and drop it unless the plaintext is
   an SDP (first line `v=0`).

A session takes each event once, by event id, whichever relays deliver it, and remembers
only the ids of events that passed these checks: a relay that sends a forgery under a real
event's id must not make the real one look like a repeat. It drops its own events, which
relays echo, before any of this.

Presence is kept per sender session key: the newest event by `created_at` wins, and a
`disconnect` wins a tie with a `connect` of the same second. A peer is gone at its
presence's `expiration` or at its `disconnect`.

A `disconnect` is kept until it is 60 s old, so an older `connect` replayed later does not
bring its peer back.

**Bounds.** A session MUST bound what strangers can make it hold or do. The reference
library: at most 256 peers' presence per room; one negotiation in flight per peer (two
during a video room's glare, §6.9) and 16 per room, of which at most 4 are offers of its
own awaiting an answer (so presence from keys that never answer cannot take the slots that
answering needs); 8 directed events decrypted per sender per 30 s; the ids of the last 4096
events taken; and relay messages over 70 KiB (UTF-8) dropped unparsed.

### 6.6 Connecting

- **Presence.** A session sends `connect` when it joins a room and every 30 s after, with
  `expiration` = `created_at` + 90, and `disconnect` when it leaves (best effort).
- **Telling a newcomer.** Relays keep no ephemeral event, so a session that joins hears of
  a member only at the member's next presence, up to 30 s away, and in a stream swarm's
  room the session with the lower key is the one to offer (below). So in a stream swarm's
  room, on a valid `connect` from a peer it held no presence for, whose key is lower, and
  with room for another peer, a session sends its own `connect` again, out of turn: a node
  each time, a page at most once per 30 s per room, since most members of a busy room are
  pages. A video room tells newcomers by its own rule (§6.9).
- **Spacing.** A session never sends two `connect`s in one room less than 10 s apart, out
  of turn or not, as NFX-04 §2 admits one presence per 10 s per key, room and type. One due
  sooner is sent when the 10 s have passed, not dropped, and one such serves every
  newcomer seen meanwhile. A `connect` sent only to a relay that has just been connected,
  which has none of the session's, is not counted.
- **Who offers (glare).** In a stream swarm's room, on a valid `connect` from a peer it is
  neither connected nor connecting to, and with room for another peer, the session whose key
  is lower
  (comparing the 64-character lowercase hex strings) sends an offer; the other waits for
  it. If an offer arrives from a peer while the session's own offer to that peer is
  pending, the same rule decides: the lower key's offer stands. The higher side drops its
  own offer and answers; the lower side ignores the incoming one. In a video room only a
  session that wants files offers (§6.9), and §6.9's glare rule, which lets the side that
  serves start-up files answer, decides there.
- In a stream swarm's room an offer opens one data channel, ordered and reliable, which
  carries p2p-media-loader's peer protocol (§2). Its label is not significant: a peer takes
  the first channel that opens as this one. Once it is open, an offerer that implements
  §6.10 opens the file channel beside it, never with the offer. In a video room the offer
  opens the file channel alone (§6.9).
- The offerer applies only the answer whose `e` names its pending offer.
- An offer unanswered within 15 s (an honest answer takes ICE gathering, at most 5 s, and
  two trips through the relays), or a connection not open within 15 s of the answer, has
  failed. The offerer may try that peer again at a later `connect`, after a backoff: 30 s,
  doubling with each failure, at most 10 min. Without it, a key that announces itself and
  never answers would cost every lower key an offer per presence.

### 6.7 Privacy

- Relays, and anyone reading them, see: room keys (which the catalog maps back to videos
  and renditions, §6.1); session keys and session ids; who signals whom and when (`p`,
  `e`, timing); the size of each ciphertext; and the IP address of every WebSocket
  client.
- The SDP, and with it every candidate address, is encrypted to its receiver: relays do
  not see the addresses peers punch with.
- Anyone who can derive a room can join it and see its members' session keys. By
  announcing presence it receives offers from every member whose key is lower, and by
  sending an offer it receives the others' answers: either way it learns their addresses,
  public ones included. That is what a tracker's swarm gives away too (§1), and why a page
  says so before it joins the mesh.
- A session key is per session: a viewer is linkable across the rooms of one session
  (the video and the renditions it plays), not across sessions, beyond what its IP address
  links.
- A video room (§6.9) shows relays which session keys start or serve a video from before
  they hold its hash list, starts that fail included; its key maps back to the video
  through the catalog, as a stream room's does. A node's presence there shows which videos
  it serves, which its stream rooms and beacons show already.
- A peer that serves start-up files (§6.10) tells each peer it answers that it holds that
  video's start-up files and, by `have`, which renditions it holds, whole or in part; its
  addresses reach those peers through ICE, as in a stream room. A page that does not want
  strangers who join a video room to reach it serves nothing and leaves the room once it has
  started. A server that answers `beacons` with its own beacon links its session key to its
  beacon key for the peers it answers.
- A page that seeds kept videos (§7.4) is in the rooms of each of them for as long as it is
  open. Its relays see its IP address in all of those rooms. One key per kept video keeps
  anyone else in the rooms from listing them under one key; the IP address still links
  them (NFX-18 §7).
- What a page keeps (§7), every page of its origin can read and change, and so can whoever
  controls that origin or a gateway in front of it.

### 6.8 No TURN

TURN is not part of NFX (§1), and this profile has none: no TURN server and no NIP-DC
TURN (kind 25051), so no relay carries a byte of video. A pair that cannot punch
(symmetric NAT on both sides, some CGNAT) fails at the connection timeout, and each page
keeps fetching from its origin or a bridge, if it has one; a page that takes its files from
peers only (§1), or has no origin, waits for a peer it can reach. Issue #71 tracks the
rest: native endpoints with full ICE, and a NAT test.

### 6.9 Video room

A page that holds only a video's signed manifest cannot derive the rooms of §6.1: a stream
swarm ID needs a rendition id, which only the hash list names. So each video also has a
**video room**, derived from the manifest's address alone:

```
video room ID = "nfx/1/web/video/38504:" + creator key + ":" + namespace + ":" + video-id
```

- `creator key` is the manifest's author (NFX-02 §1), 64 lowercase hex, and
  `<namespace>:<video-id>` its `d`: the ID is the prefix and the manifest's address, the `a`
  value of the video's beacons (NFX-03 §1) and lookups (NFX-17 §1). Two creators who use the
  same video-id on one network meet in different video rooms (they share stream rooms, §2,
  which name no creator).
- Its key pair is derived as in §6.1, with the video room ID in place of the stream swarm
  ID. No video room ID is a stream swarm ID: those continue `nfx/1/web/nfx:` (a namespace
  begins `nfx:`, NFX-01 §2) and this one `nfx/1/web/video/`. `mesh-signal.json` pins the
  derivation (`video_rooms`).
- A video room exists only in Nostr signaling: it has no tracker swarm. Its events are those
  of §§6.2–6.5, unchanged; presence content stays empty.

**Who is there.**

- A node that serves start-up files on the file channel (§6.10) joins the video room of each
  video it serves while it is in at least one of that video's stream rooms, with the session
  key of its stream rooms (§6.4). The room counts toward its limit of rooms.
- A page that takes its start-up files from peers (§6.10 "Starting from a manifest") joins
  the video room of the video it opens when it starts, before it has the hash list; one that
  asks an origin first joins it only to serve start-up files, once it holds them. A page stays
  while it plays that video and serves start-up files. One that serves none may leave once it
  holds the files it needs, and joins again before it offers there later (below): for a file
  it needs then, or to pick its levels again.

**Who offers.** The video room is for starting, not for trading segments, so §6.6's rule,
under which every pair present connects, does not apply in it:

- A session offers in a video room only while it **wants** start-up files: from joining until
  it holds the hash list, the master playlist, and the media playlist and init of each
  rendition it offers (§1); later only when it needs one that no peer it is connected to
  delivers, and when it picks its levels again (§6.10 "Which levels"), which needs the `have`
  of peers it may no longer reach. It offers whatever the order of keys, with at most 3 of
  its offers pending at once, only to present peers that no file channel it holds may serve:
  it has none open with them, or the one it has carries a `hello` with bit 0 clear (§6.10).
  For a peer it already reaches in a stream room it waits for the peer's `hello` on that
  connection's file channel (at most 3 s, §6.10), and neither asks there nor offers to the
  peer meanwhile; then it asks over that channel when the `hello` has bit 0 set, and offers
  to the peer in the video room when it has bit 0 clear or never comes: a node that would
  serve the stream room's `<namespace>:<video-id>` for more than one creator answers nothing
  there, and serves each of those videos in its video room, whose ID names the creator. It
  picks among present peers at random: a session key says nothing of who holds what.
- A session answers a video-room offer only if it serves start-up files and holds fewer
  video-room connections than its limit (the reference library: 4; a node: a quarter of its
  connection limit, at least 2), within the bounds of §6.5, whether or not it reaches the
  offerer in a stream room.
- **Glare.** When two sessions that both want files offer to each other, only one that serves
  start-up files can answer, so glare there goes by what each serves, not by keys alone; and
  neither knows whether the other serves. A session that serves none keeps its own offer and
  ignores the other's. One that serves answers the other's offer, and drops its own when its
  key is the higher (§6.6) but keeps it when its key is the lower. So one offer is answered
  whenever either serves: the lower key's when both do. A lower key that serves then holds
  two negotiations with that peer, its offer and its answer: the one exception to §6.5's one
  per peer, and it lasts only until a connection with that peer opens or both fail (15 s,
  §6.6). Both count toward §6.5's negotiations in the room, and the offer toward its 3
  pending offers here. A session keeps one video-room connection per peer: once one opens, it
  drops its pending offer to that peer and any other negotiation with it, and neither counts
  as a failed offer (§6.6).
- A session that wants nothing never offers there, so viewers that have started do not
  connect to each other through it.

**Telling newcomers.** Relays keep no ephemeral event, so a newcomer hears of a room's
members only at their next presence, up to 30 s away. A session that serves start-up files
and has room for another video-room connection sends its presence again, out of turn, when
it first sees a peer's `connect` in the video room: a node at most once per 10 s per room, a
page at most once per 30 s per room, since most members of a busy room are pages. No presence
goes out within 10 s of the session's last one in that room, out of turn or not (NFX-04 §2
admits one per 10 s per key, room and type): one due sooner is sent when the 10 s have passed,
and it serves every newcomer seen meanwhile.

**Ending a connection.** A video-room connection exists to carry the file channel. The side
that asked closes it once it holds what it wanted from that peer, none of its requests is
open, and 30 s have passed since its last request. The side that serves closes it 20 s after
the file channel opened, or 20 s after it finished sending its last answer (the last message
of a `data` … `end` transfer, or a `missing`, `busy` or `have`) when that is later, and never
while a request it made or admitted is open or bytes of an answer are still queued: a peer that
asks nothing holds a connection for at most 20 s, and a long transfer is never cut by this rule.

**Beside the stream rooms.** The video room replaces nothing of §§6.1–6.6. It is where a
page that holds only the manifest meets peers that hold the rest. Once the hash list has
verified, a page joins the stream rooms of its levels as before, and their connections
carry segments and, beside them, the file channel.

### 6.10 File channel

The **file channel** carries a video's start-up files between peers: its hash list, master
playlist, media playlists, init segments, and `thumb` and `subtitle` files (NFX-05 §2). It
never carries a media segment, which travels over p2p-media-loader's peer protocol as
before. It also carries a server's signed beacons (below). With it a page needs no origin to
start.

**The channel.** A WebRTC data channel, ordered and reliable, labelled **`nfx-files/1`**
(not NFX-12's Protomux protocol `nfx/files/1`, whose four messages it carries).

- On a stream-room connection (§6.6) the offerer opens it once the first channel is open,
  and never with the offer: a peer that predates this section takes the first channel that
  opens as p2p-media-loader's, whatever its label, and must not be handed this one. Only the
  offerer opens it.
- On a video-room connection (§6.9) it is the only channel, opened with the offer.
- A peer takes a channel as the file channel by its label alone, and closes any other channel
  opened after the first.
- The channel's **video** is that of the room its connection was made in: the video room's;
  on a stream-room connection, whose ID names no creator (§2), the one video a side plays or
  seeds under the stream swarm's `<namespace>:<video-id>` with the session key it uses there
  (a page seeds one video per key, §7.4). A side that would serve that `<namespace>:<video-id>`
  for more than one creator answers nothing on the channel: its `hello` has bits 0 and 1 clear
  (below), and it serves those videos only in their video rooms, which name the creator.

**Messages.** Each is one data-channel message, sent as binary: a type byte, then the body.
Integers are little-endian. Types 0 to 3 carry NFX-12 §4's messages byte for byte after the
type byte. Either side may ask and either may serve on one channel; "requester" and "server"
name the roles in one exchange.

| Type | Name | Sent by | Body |
|---|---|---|---|
| 0 | `get` | requester | `req` (u32) ‖ `sha` (32 bytes): exactly 36 bytes |
| 1 | `data` | server | `req` ‖ 1 to 16,379 bytes of the answer |
| 2 | `end` | server | `req`: exactly 4 bytes |
| 3 | `missing` | server | `req`: exactly 4 bytes |
| 4 | `hello` | both | version (u8, 1) ‖ flags (u8): exactly 2 bytes |
| 5 | `cancel` | requester | `req`: exactly 4 bytes |
| 6 | `busy` | server | `req`: exactly 4 bytes |
| 7 | `list` | requester | `req` ‖ `root` (32 bytes): exactly 36 bytes |
| 8 | `have` | server | `req` ‖ UTF-8 JSON, 2 to 2,048 bytes |
| 9 | `beacons` | requester | `req`: exactly 4 bytes |

- A `data` message is at most 16,384 bytes in all (NFX-12 §4's 65,536-byte frames are not
  used here). A sender never sends a message larger than its peer's `max-message-size`
  (RFC 8841 §6.1), read from the peer's SDP: 65,536 bytes when it names none, any size when
  it names 0. To a peer with a lower limit a `data` message carries less of the file, at
  most that limit less its 5-byte header. A side does not use the file channel, and closes
  it when it opens, on a connection whose peer's limit is below 2,053 bytes (the longest
  `have` with its header). A file spans as many messages as it needs.
- A message of another length or of a type not in the table, a `hello` of another version or
  a second `hello`, a malformed `have` (below), or a ninth open request (below) is a protocol
  error: the receiver closes the channel, and a video-room connection with it. A new type is
  never added under this label: it takes a new one (`nfx-files/2`), as NFX-12 §3 rules for
  Protomux.
- **`hello`.** Each side sends it first on the channel. Flag bit 0: it answers `get` and
  `list`; bit 1: it answers `beacons`; other bits are sent as 0 and ignored. A side sends a
  request only to a peer whose `hello` has arrived with that request's bit set. A peer that
  sends no `hello` within 3 s of the channel opening does not speak this version: the
  channel is closed.

**Requests and answers.**

- Every request, `get`, `list` or `beacons`, carries a `req` its requester has never used on
  the channel for any request, so each answer names one request.
- `get` asks for one file by its sha256, as NFX-12 §4's does: `sha` equal to the manifest's
  `root` asks for the hash list. A requester never has two open requests for one `sha` on a
  channel.
- The server answers with the file's bytes in order, in `data` messages tagged with `req`,
  then `end`; or with `missing` (it does not hold the file, or will not serve it); or with
  `busy` (it is over a limit now: ask elsewhere). A server that stops serving a file whose
  answer has begun (its revision withdrawn) ends that answer with `missing` in place of the
  rest, while the channel stays open; the requester discards the bytes it got. If the channel
  or its connection closes instead, no `missing` comes, and the requester discards the bytes
  it got as well. This happens, for example, when the last revision of the video is withdrawn
  and the server leaves its rooms. A requester accepts answers to different requests
  interleaved.
- `cancel` ends an open request: the server sends nothing more for it. A requester ignores
  any answer for a `req` that is not open; it may have crossed a `cancel`. One such answer
  still counts: the first `data` of a `get` it cancelled, toward that file's two sends
  (below), as the server counts it.
- `list` asks which renditions of the hash list `root` the server holds, for a hash list of
  the channel's video only. `have` answers it: a JSON object `{"whole":[…],"part":[…]}`, two
  arrays of distinct integers from 0 to 31, none in both arrays (other members are ignored).
  Each is the index of a rendition in that hash list's `renditions` (0 for the first), and a
  server names only indexes below the list's length. A
  rendition is named by its place, not its id, so every `have` fits the bound whatever the
  ids are (the largest, written compactly, is 107 bytes). A hash list has at most 32
  renditions (NFX-05 §2), so a `have` can name every one. `whole` names the renditions whose
  media playlist the server holds with every file that playlist names (its init and every
  segment); `part` names those whose media playlist and init it holds with at least one
  segment but not all. Both arrays are empty when it holds neither. A server names only
  renditions whose segments it also serves in their stream rooms (§§2, 6.1); one it holds but
  does not serve it names in neither array. A server answers
  `missing` for a hash list it does not hold, and for one of another video even when it
  holds it, as for `get` (below). Whether a `have` is malformed never depends on the list's
  length: it is malformed when it is not such an object, one naming an index over 31 or an
  index in both arrays included, so for a list of 32 renditions index 32 is malformed, though
  it is also past the list's end. A well-formed `have` that names an index at or past the
  list's length, such as `{"whole":[5],"part":[]}` for a list of 3, is no error: the
  requester ignores it.
- `beacons` asks for the server's beacons of the channel's video (below). The answer is
  `data` messages then `end`, whose bytes are a JSON array of 1 to 4 signed kind-20464
  events, each in the compact form of NFX-17 §1.2 and at most 16,384 bytes, the whole at
  most 65,536 bytes; or `missing` when it has none to give.

**What a server serves.** Only files listed in a hash list **of the channel's video** that
it holds and has verified against its manifest's `root` (NFX-05 §§4–5), with a role other
than `segment`, and that hash list itself. Any other `sha` is answered `missing`, even one
it holds for another video, and `list` answers only for hash lists of the channel's video,
so a channel is never an oracle for what else a peer holds (as NFX-12 §4). A page serves
only its session's hash list and files of it that it has verified in that session. A node
serves from its store, which verifies on read, as it does segments.

**Receiver duties.** A requester:

- reads at most the file's `size` from the hash list, the hash list itself at most 16 MiB
  (NFX-05 §2's bound, so every valid hash list fits), and a `beacons` answer at most 65,536
  bytes; more bytes, or `end` before a file's size, is a mismatch;
- verifies before it uses, keeps or serves a byte: the hash list hashes to the manifest's
  `root` and names its video with as many files as its `segs` (NFX-02 §3, NFX-05 §2); any
  other file hashes to its listed sha256, a playlist obeys the content-name rule, and no
  other file begins as a playlist (NFX-05 §§3–4);
- on a mismatch drops that peer for the session (NFX-05 §4): it closes every connection it
  holds to that session key and takes nothing more from it.

**Flow control and limits.**

- A server queues at most **256 KiB** of `data` per channel ahead of the transport
  (`bufferedAmount` in a browser) and writes more only once it has drained, so a large file
  never holds the connection's segments back. It sends one file at a time per channel, in
  the order the requests came, and may send `missing`, `busy` and `have` between two `data`
  messages.
- At most **8 open requests** per channel in each direction: each side has at most 8 of its
  own requests open with its peer, whatever the peer has open with it, so requests that cross
  in flight never add up and never close the channel. A request is open for its requester
  from when it sends it until it receives its last answer (`end`, `missing`, `busy` or
  `have`) or sends its `cancel`, and for its server from when it arrives until the server
  sends that last answer or receives the `cancel`. The channel is ordered, so a `cancel`
  reaches the server before any request its requester sends after it: a server may count a
  cancelled request open until that `cancel` arrives, but when a request arrives it never
  counts more of its peer's requests open than the peer did when it sent it. A requester that
  wants more waits for an answer; a ninth open request from a peer is a protocol error.
- A server charges each request to a per-connection budget, and sends one file at most twice
  on a channel, so a peer cannot turn small requests into repeated large uploads: a `get`
  counts once the server has written its first `data` to the transport, not merely queued it,
  so one cancelled, or answered `missing` or `busy`, before then costs nothing, and a `get`
  for a file already sent twice there is answered `missing`. Such a file is unavailable from
  that peer while the channel lasts: a requester counts the `get`s of a file whose first
  `data` came on a channel, one that came after its `cancel` included, so both sides count
  the same sends, and after two it asks that peer for that file no more there, but looks for
  it elsewhere (below). A new connection to that peer, once this one has closed (an idle
  video-room connection closes after 20 s, §6.9), opens a channel with a count of its own, so
  the limit bounds the uploads of a file per connection and never keeps a connection open
  with retries. A node charges the budget its segment requests already use: requests on both
  channels of a connection stay within 60 at once and then 20 a second, a connection over it
  is dropped, and the bytes queued on both channels together stay within 16 MiB. Over its
  budget for all connections, a node answers `busy`. The reference library allows 30 at once
  and then 10 a second per connection, and closes the file channel of a peer over it.

**Choosing peers.** A requester asks one peer at a time for a file and builds the file from
that peer's bytes only, as NFX-17 §4.3 says of sources: it gives up on a peer for a file when
4 s pass with no byte from that peer on the channel, of any file (a server sends one file at
a time, in the order asked, so a `get` queued behind another is waiting, not stalled), or
when the peer sends below that section's floor, and sends `cancel` for each request it gives
up on, so none keeps holding one of its 8 open requests there; it joins a request that has
had no byte for 2 s with one to another peer, at most 3 at once; and it moves on after
`missing`, or after `busy` (asking that peer again no sooner than 5 s later). It asks first
the peers that have delivered it a file that verified, then, for a rendition's playlist or
init, the peers whose `have` names the rendition, then the rest at random. When every
connected peer has failed a file, it offers to more peers of the video room (§6.9) and waits
for a new peer or 10 s, whichever comes first, before it tries again.

**Which levels.** `have` does for peers what an `https` endpoint's `renditions` and an
origin's answers do for origins (§1, NFX-03 §5). A page looks only at the renditions it may
offer: its allowed levels. It offers a level for an allowed rendition that a connected peer's
`have` names in `whole`, and only once that rendition's media playlist and init have
verified, from any peer. It probes the allowed renditions named only in `part` too, beside
those named in `whole`, within the same 8 s (step 3 below): as two queues, three probes at a
time each (six for one when the other is empty), so renditions named in `whole` whose probes
stall never keep the others from being probed. It offers them, on the same condition, when no
allowed rendition named in `whole` has verified: none is named so (a video whose seeders are
gone, played from its viewers), or the peers that name one answered `busy` or failed
throughout. Which segments each peer holds then comes from p2p-media-loader's announcements
in the stream room, and a segment no peer holds is waited for, or rescued where the page may
(below). A `have` is a claim, and the segments may still not come. A page that takes segments
from peers only (a page with no origin always does) and whose playback has stood still for 15
s waiting for one segment, the one it needs next, whatever bytes of it or of later segments
peers send meanwhile (a peer that sends it too slowly to keep playback going is no better
than one that sends nothing), sets aside the rendition it waits for and picks its levels
again by the rules above among the others, then plays on from where it waited. So the
renditions named in `part` get their turn when no other named in `whole` verifies. A page
sets each rendition aside at most once in a session. When no other verifies, it offers again
all it had set aside, and from then on it sets none aside but keeps choosing: it offers every
allowed rendition that a connected peer's `have` names, in `whole` or in `part`, once that
rendition's media playlist and init have verified, including those named by peers that join
later. After each further 15 s that playback stands still waiting for one segment with no
byte of it from a peer meanwhile (bytes of segments after it, fetched ahead, do not count),
it picks its levels again by that rule and moves playback to the offered rendition it has
waited for least recently (one it has not waited for since the restore first), so a rendition
that sends nothing is never kept while another verified one is offered. Moving playback
restarts the segment it waits for from its first byte (a player drops a segment it has in
part), so these rules bound the restarts: before the restore each rendition is set aside at
most once, and after it playback moves only once 15 s have passed with no byte of that
segment, so a restart comes only after its transfer has stopped for 15 s (the bytes that came
before then are dropped), never more than one per 15 s, and a segment that keeps coming,
however slowly, is waited for. When no connected peer names an allowed rendition whose
playlist and init have verified, it keeps its levels and playback where they are, and picks
again after the next 15 s, by which time it has offered to more peers (below). A `have`
counts only while its peer is connected, and a video-room connection closes once idle (§6.9),
so before it picks its levels again a page offers to more peers of the video room, as when it
wants a file (§6.9, joining it again if it left), and asks each new peer `list`: a peer whose
connection has closed can name its renditions again. It waits for a rendition its viewer
picked. A peer whose `have` names a rendition and then answers `missing` for its playlist or
init has its `have` ignored for the rest of the session, unless the page had already counted
two sends of that file from that peer on the channel: that `missing` is the limit's (above)
and says nothing of what the peer holds. A `have` orders peers and selects levels; it never
makes a page trust a byte.

**Starting from a manifest.** A page that holds a video's signed manifest, verified (NFX-02
§4), signals over Nostr, and asks peers first or only for its files (§1; a page with no origin
always does):

1. joins the video room (§6.9) and offers to the peers it meets;
2. asks one of them for the hash list, joining another to the request after 2 s without a
   byte, and verifies it;
3. asks its peers `list`, and fetches the master playlist and, for each rendition it may
   offer (at most 32, six at a time as above, 8 s in all), its media playlist and init, each
   verified;
4. offers the levels above, starts the player, and joins those renditions' stream rooms
   (§6.1), whose connections carry the file channel too;
5. keeps the start-up files it verified, which answer its own player's loads, and serves them
   on the file channel while it stays in the video room.

A page given origins as well MAY rescue a start-up file over HTTPS (§1): only the file it is
waiting for, and only once peers have had their wait (the reference library: `peerWaitMs`,
4 s by default, for a first peer with a file channel, then the give-ups above). It offers its
origins' renditions only when no peer confirms any within the 8 s of step 3. A page with no
origin takes every file from peers, start-up files and segments, whatever source policy it was
given (it has nothing to rescue with): it waits for peers, and SHOULD say that it is waiting.
When the master playlist, or every allowed rendition, is still unverified at the end of step
3's 8 s, it stays in step 3 and does not fail: it still wants files, so it offers to more
peers of the video room (§6.9); it asks each new peer `list`, asks again for the master
playlist and probes again whenever a new peer is ready or 10 s have passed, and goes on to
step 4 once the master playlist and an allowed rendition have verified.

A page that asks an origin first (§1; `https-first`, §7.3) takes its start-up files from its
origins and offers their renditions, as §1 and NFX-03 §5 say: these steps are not how it
starts. A page with no origin never asks one first, whatever it was given.

**Beacons over the file channel.** Beacons (NFX-03) travel through relays, which a page may
not reach, and presence cannot carry one (§6.5: its content is empty). A server MAY answer
`beacons` with its own newest public beacon of the channel's video, if it has one, exactly as
it signed it, and with others it holds (below): at most 4 in all, its own first, then the
creator's. Only public beacons travel here, since a peer of the video room may be anyone, as
a gossip envelope's reader may (decision record 0114, point 4): a server's own is the beacon
it sends to relays it reaches at a public address, never the one for relays on its own
networks (NFX-03 §4), and it serves any beacon, its own included, only when none of its
endpoints names an address that NFX-03 §4 keeps off a beacon for public relays: anything but
a public unicast address (private, shared, loopback, link-local, unique-local, documentation
or another special-purpose address, a 6to4 or other address that embeds one included), in an
`iroh` endpoint's `addrs` or tickets, a `stun` endpoint's `addrs` or the host of an `https`
endpoint written as an address. It leaves out such a beacon whole, never changing one. A
reader:

- takes an event only if it passes every NFX-03 check at the reader's clock, its `a` is the
  address of the video the reader plays (so its creator is the manifest's author), and its
  `created_at` is at most 30 s ahead of the reader's clock (NFX-03 allows 15 min; a peer
  serves the beacon it holds now);
- keeps per signer the newest by `created_at`, drops it at its `expiration`, and refuses one
  older than the one it holds;
- trusts it as NFX-17 §§4.1–4.2 trust a beacon that came in a tell. A beacon signed by the
  creator its `a` names is **the creator's own** (tier 1) wherever it came from, so §1's
  rule 3 takes its `stun` endpoint. A key with a positive trusted score (NFX-16 §4) is tier
  2. Any other key is a pool entry (NFX-17 §4.1): its `https` endpoints only, no weight in
  any count, and no STUN server or tracker of its naming. A beacon is a hint however it
  arrives (NFX-03 §7);
- reads at most one `beacons` answer per peer per 30 s.

A peer that serves another's beacon serves the exact event it received, verified and live,
never re-signed or changed. A page serves only beacons of keys it holds in tier 1 or 2, and
of keys whose beacon it received from a peer that has since delivered it a file that
verified. So keys that only flood beacons are not spread by honest pages. A node that must
not link its session key to its beacon key (§6.7) does not serve its own.

**Vectors** (generator `filechan.py`). `file-channel.json` holds every message,
a transfer that spans three `data` messages, a `have`, a `beacons` answer, and beacons a
reader takes, with the tier it gives each; `file-channel-invalid.json` holds every message
that MUST close the channel and every beacon a reader MUST refuse.

## 7. Keeping and serving

A page MAY keep what its user watches, and serve it, as NFX-18 says for any keeping client.
This section carries NFX-18 §5's rules for browsers, and says where a page that keeps takes
each file from. Everything else (the reasons, the budget, the notice and the switch) is
NFX-18's.

### 7.1 Storage

- A page keeps files in the browser's own storage for its origin (IndexedDB in the reference
  library), within a cap its user can see and change, and within what the browser grants.
  Browsers clear such storage on their own terms: a page cannot promise to keep anything.
- A file is stored under the hash list root it belongs to and its sha256, never under a name
  a peer, a transport or a swarm chose (NFX-18 §3). A page SHOULD write a file's bytes and
  its index entry in one transaction, so that a store never holds one without the other.
- Every page of an origin can read and write its storage. A page MUST verify a file's
  sha256 each time it reads the file from storage, before it plays or serves it. A file that
  fails is deleted and fetched again like any missing file (NFX-18 §3).
- At the cap, a page removes videos kept only as `watched`, the least recently played
  first, and never one that plays in any of its origin's tabs (NFX-18 §2.4).

### 7.2 When a play is kept

- A page MUST NOT write anything of a play before the minimum of NFX-18 §2.1. It counts
  seconds of media actually played; a seek counts nothing. What a shorter play fetched is
  dropped from memory when the play ends. A shorter play adds no reason and removes none
  (NFX-18 §2.1): a video kept before stays kept, and a shorter play evicts none of its
  stored files. A stored file that fails its sha256 is still dropped (§7.1).
- Once a play reaches the minimum, the page writes every file it fetched for the play and
  every file it fetches later, each verified before it is stored. It fetches nothing over
  HTTPS for keeping (NFX-18 §2.1, decision record 0109). It MAY bound the memory it holds
  files in before the minimum; a file over that bound is not kept by the play, unless the
  play fetches it again after the minimum.
- A video its user removes stays removed: a play that has written anything of it, or found it
  kept when it began, writes nothing more of it, in any of the origin's tabs.
- Keeping SHOULD NOT change what the player fetches ahead: what a page holds in storage does
  not count against the memory the player budgets for segments ahead of the playhead.

### 7.3 Where a file comes from

A page that keeps, or that speaks the file channel (§6.10), asks for each file in tiers. Its
keep store comes first, whatever the session's `segmentSource`. For a start-up file the tiers
after it follow `segmentSource` (decision record 0112): with `peers-then-https`, the file
channel, then HTTP origins; with `peers-only`, the file channel alone; with `https-first`,
HTTP origins, and the file channel only for a session that has no origin. A segment never
goes to the file channel: one the keep store does not hold is p2p-media-loader's, from peers
and, where the session asks origins, over HTTP (§1).

- A tier is asked by the file's HTTP path (`<root>`, or `<root>/<content name>`) and told
  the sha256, role and size the hash list gives the file. It answers with bytes it has
  verified, or with nothing; "not held" is an answer, not an error. The page verifies the
  bytes again before it uses them.
- A tier that answers nothing hands on to the next at once. Each tier but the last that can
  still answer has a deadline, after which the next tier starts too; the first bytes that
  verify are used, and the other tiers are stopped.
- A file has failed only when every tier has failed it. A page with no origin to ask does
  not fail a file for that.
- A page MAY offer a rendition whose playlist and init its keep store holds, verified, as if
  an origin had answered for it (§1).

### 7.4 Serving

- A page serves kept files only through the mesh (§2, §6), never over HTTP.
- A page that seeds a kept video it is not playing uses a session key of its own for each
  kept video it seeds (§6.4). One key for all of them would let anyone in its rooms list
  everything it keeps.
- At most one tab of an origin seeds at a time.

## Changelog

- Draft 2026-09-16 — initial.
- Draft 2026-09-16 (review fix): infohash derivation made unambiguous (byte-slice
  then hex).
- Draft 2026-09-23 — wire token `nfx`: headers `X-NFX-*` (ADR 0008 §2). Plan
  amendment 5: §3 rewritten. Browser peers are paid over pay/1 on the
  p2p-media-loader data channel through a maintained v4 fork (per-upload gate). The
  mesh window is counted in whole NFX-05 files, and earnings are written through to
  NIP-60, never to browser storage. The earlier text left mesh payment to bridge
  policy. §4 maps ad mode onto licensed videos.
- Draft 2026-09-23 (spike S3; sovtech's decision, ADR 0008 addendum). One swarm per
  rendition: stream swarm ID `nfx/1/web/<namespace>:<video-id>/<rendition-id>`, tracker
  infohash `base64(sha1(id)[0..15])` (p2p-media-loader v4 `computeInfoHash`), streams
  mapped to renditions by playlist content name. The `webrtc` endpoint drops `infohash`
  and gains an optional `renditions`. The old per-video `hex(sha256(…)[0..20])` could not
  be announced by any p2p-media-loader v4 peer.
- Draft 2026-09-24 (M1 mesh built). §1: every segment is verified whatever its source;
  pages are configured with trackers like relays; trackers admit only swarms they can
  name. §2: the external segment id is the VOD playlist position; bridges serve only
  verified bytes; the swarm ID carries no p2p-media-loader protocol version. Evidence:
  `web/player/e2e-mesh.ts` (a real player, the embedded tracker and the Rust bridge, PASS
  3/3).
- Draft 2026-09-24 (M2.0 audit): §3.2 counts every admitted upload request, not only
  whole deliveries. The old rule let aborted transfers go unpaid without bound.
- Draft 2026-09-24 (M2.0 second audit): §3.2 follows NFX-07 §3 as reworked. The service
  limit is per peer across videos, plus the global cap. Refused requests are not owed,
  and earnings are written through after the ack, which now follows the swap. Mesh
  identities are self-chosen, so the global cap is the bound.
- Draft 2026-09-24 (M2.0 fourth audit): §3.2 follows NFX-07 as revised. The window is
  per account, and a refused upload request is answered with pay/1 `refuse`.
- Draft 2026-09-24 (M2.0 sixth audit): §3.2 lists `refuse`, allows several pay sessions
  on one account as NFX-07 does, and holds the data channel to NFX-07 §2's delivery rule.
- Draft 2026-09-29 (M2.0 twenty-ninth audit,
  `docs/nfx/reviews/2026-09-24-m2.0-twenty-ninth-audit.md`).
  - §3: a page pays from the user's NIP-60 wallet, which other clients share, only with
    proofs fresh from a swap of its own, as NFX-07 §3a now says of every client of a
    shared wallet. Every payment a page makes or earns has a record, written before any
    swap of it is sent: the first swap's inputs and a NUT-13 seed of the record's own in
    the wallet, encrypted as its token events are and accepted by one of its relays; the
    rest (the payee or payer, the sending time from which NFX-07's 180 s wait counts, the
    relays, each swap's keyset and counters, what each swap came to) in the page's
    storage partition, nothing there able to spend. What the swaps make stays in the
    record until it is in the wallet. Each record has a Web Lock, which the page that
    made it holds until the record ends; another page of the partition takes the record
    up only once that page has closed, reads it again, learns what each swap did as
    NFX-07 says (restoring its outputs, NUT-09, before calling any proof spent), and
    writes what the record holds into the wallet. A partition never opened again loses
    what its records hold, at most one payment per payee and the rest only from swaps
    whose pages closed before writing it: a stated concession. NFX-07's client, a
    watcher (§3a) or an origin's client (§4), is the partition: its pages keep its
    standings in its storage and change them under a Web Lock, so a lying payee takes
    one payment per name per partition: a stated concession. A page's mesh identity and
    ledgers are its own, so a closed page's payment that awaits a seeder's quote is
    settled by none, and the partition pays that seeder nothing more: a stated
    concession. (Was: nothing said where a page keeps its standings, its proofs in
    flight or what its outputs derive from, which pages share them, which page acts on
    a payment in flight, or how a swap's outcome is learnt once its page closes.)
  - §3.1 says how a browser pays an origin under NFX-07 §4, rule by rule. A paid request
    is a `fetch` of `<base>/<sha256>` in `cors` mode, with no other header a preflight
    must allow, that follows no redirect (a redirect is a refusal), sends no credentials
    and is answered from no cache, the page's service worker's included; never an
    `XMLHttpRequest`. The page pays only an origin that sends what NFX-07 §4 now says (a
    preflight answered `204` allowing `X-NFX-Pay`, `Access-Control-Allow-Origin: *` on
    every answer, `X-NFX-Price` and `X-NFX-Mints` exposed). No loader timeout or dropped
    load stops a paid `fetch` before 180 s from its sending time; it fetches the whole
    file, never a `Range` resume; and no retry or second load from that origin is paid
    while it or its reclaim runs. A `GET` the browser sends after the sending time (a
    slow preflight, a busy connection) comes late, as NFX-07 §4 concedes. A failed
    `fetch` is a paid request with no final status, reclaimed 180 s after its sending
    time, and a `402` the page cannot read names no price. (Was: the request hooks
    attach the headers, which a browser could not send or read across origins; hls.js's
    default loader follows a redirect with the token; the loaders' timeouts, aborts,
    retries and `Range` resumes each broke a rule of NFX-07 §4.)
  - §3.2: a payment earned has a record too (§3), so what a closed tab earned and had
    not written through is its partition's to write (was: lost with the tab), and an
    earning page's swaps derive their outputs from their records' seeds.
  - §3: a page put in a back/forward cache has closed, for this section, from its
    `pagehide`: the browser frees its locks as it unloads the page (Web Locks §2.6), and
    another page may take its records up. Shown again, it holds none of the locks it
    held: it lets go of each first, asks for each anew, and reads both parts of a record
    again under the new lock before it acts. A page frozen in a background tab still
    holds its locks. A page asks for no lock it holds.
  - §3: the partition's id is made once, by the first page of the partition to pay or
    earn, before it makes any record, under the Web Lock its standings are changed
    under, so pages that open together make one id.
  - §3: the record rule is open mode's. The two licensed-mode requests of a page that
    pays or earns that move value and are no swaps, the licence purchase and an earning
    page's `redeem`, have their records specified with licensed mode (NFX-08, NFX-09),
    not here (was: nothing; the rule speaks only of swaps). §3.3 points here.
  - §3: credit a page holds with a seeder is its ledger's, so its identity's: a seeder
    that refuses everything takes at most half a page's window ceiling for each video from
    each page (NFX-07 §3a, which now states that bound per identity).
- Draft 2026-11-09 (issue #71): §1 says where a page's STUN servers come from (its
  network's own nodes, never a third party by default; no TURN) and defines the `stun`
  beacon endpoint, registered in NFX-11 §3. A reader that does not implement it skips it
  (NFX-03 §4), so beacons that carry it stay valid to every existing reader.
- Draft 2026-11-09 (issue #71, phase 1): §6, signaling over Nostr. Kind 25050 with `i` =
  `nfx-mesh/1`, signaling-compatible with the NIP-DC draft §§2, 4–6 and not adopting its
  data plane: one room per stream swarm, its key derived from the swarm ID (not access
  control); `connect`/`disconnect` presence and NIP-44 v2 `offer`/`answer` between
  per-session keys, each with a room proof; freshness (60 s back, 30 s ahead, presence 90
  s); the lower session key offers; what relays see; no TURN. §1's second plug-in, the
  scoped-relay signaling left "TBD", is now §6. Vectors `mesh-signal.json` and
  `mesh-signal-invalid.json`; the `stun` endpoint's in `beacon-stun.json`.
- Draft 2026-11-09 (nutflix-pear#97): §1 says which levels a page offers: only renditions a
  reachable source holds (NFX-03 §§4–5, which now let an `https` endpoint name its
  renditions), narrowed further only by the page's own choice, ABR free among the rest.
  §2: a bridge that holds only some renditions lists them and joins no other swarm.
- Draft 2026-11-16 (issue #71, editorial): §6 notes that a native peer behind a DNAT may
  offer its public address as a host candidate. Nothing on the wire changes.
- Draft 2026-11-18 (issue #96): §6 says a scoped relay may carry signaling, after NFX-04's
  in-place amendment: one that lists 25050 in its NIP-11 `nfx.kinds` admits nfx-mesh/1
  events that pass the checks a reader makes without a session. Nothing on the wire
  changes.
- Draft 2026-11-19 (issue #104): §1 decentralizes who runs STUN and how clients find it.
  A STUN service announcement (kind 33478, addressable, signed by the operator: `d` the
  server's global unicast `ip:port`, `n` each network, `expiration` at most 24 h on, re-sent
  every 12 h) lets someone who seeds nothing announce a STUN server; scoped relays may carry
  it (NFX-04 as amended in place 2026-11-19). Clients SHOULD use STUN servers named over
  Nostr, by beacons and announcements, by one set of rules: their own first, global unicast
  only, ranked by distinct keys, a lone key only when nothing better exists, at most 4 in
  all; a native client offers a mapping from such a server only if it is global unicast.
  "Global unicast" is defined, the documentation blocks (RFC 5737, RFC 3849, RFC 9637)
  refused with the rest. The privacy note now covers announcements. (Was: beacon-named
  servers only, "at most a few", most-named first, documentation addresses allowed.) New
  vectors `stun-announcement.json` and `stun-select.json`.
- Draft 2026-11-22 (issue #104): §1 adds a fallback for a client whose own STUN servers gave
  no mapping: it may also ask a STUN server named by the live beacon of a seeder it is
  already signaling with, one per seeder, within the limit of 4, for that peer's connection
  only, on a port of 1024 or above, and never one only an announcement names. Since session keys are not linked to
  beacon keys (§6.4), "signaling with" is tested by address: the server's IP must be among
  that peer's SDP candidates. The rest of the selection is unchanged. `stun-select.json`
  gains `fallback` cases.
- Draft 2026-11-24 (ADR 0107): §1's selection no longer counts keys, since keys are free and
  two fresh ones could send every client to a server of their choice. Beside its own servers
  a client now uses routinely only those named by a live beacon of the video signed by the
  video's creator: global unicast, port 1024 or above, at most 4 in all. Any other server
  named over Nostr is reached only through the fallback, which now also covers a client with
  no STUN server of its own. Announcements stay valid events but are a directory: no client
  uses one on its own. Nothing on the wire changes. (Was: own first, then named servers
  ranked by distinct keys, beacons and announcements together, a lone key only when nothing
  better exists, no port floor; the fallback only for a client with servers of its own.)
  `stun-select.json`'s cases now give the creator and the beacons and announcements heard.
- Draft 2026-11-24 (ADR 0108): §1 adds STUN at the relays a client signals through. A relay
  whose NIP-11 `nfx.kinds` lists 25050 and whose `nfx.stun_port` (NFX-04 §3, amended in
  place 2026-11-24) is an integer from 1024 to 65535 names the STUN server
  `stun:<host of its URL>:<stun_port>`. A client SHOULD use it, one per relay in the order of
  its relays, after its own servers and before the creator's, at most 4 in all, each `stun:`
  URL once. The relay already sees the client's address. A host that is an IP address must
  be global unicast, and `localhost` names none; a native client resolves a name and needs
  every address to be; a client that hides its address from a relay through a proxy, a VPN
  or Tor SHOULD NOT use it. The abuse bound and the privacy note now name relays. Nothing on the Nostr wire
  changes. New vectors `relay-stun.json`.
- Draft 2026-11-26 (ADR 0109): §1 says where a segment comes from is the player's choice:
  an origin first, peers first with an origin as the fallback, or peers only. Nothing on the
  wire changes, and every segment is verified as before. §1's and §6.8's "falls back to
  HTTPS" now hold only for a player that still asks origins for segments. A player that asks
  peers only SHOULD say when it waits for a peer and when the browser's WebRTC gathers no
  UDP candidate. Playlists, init segments and the hash list still come from an origin.
- Draft 2026-11-26 (ADR 0110): new §7 carries NFX-18 §5's rules for browsers: storage of the
  page's origin, within a cap; files stored by root and sha256 and verified on every read;
  nothing written before NFX-18's minimum of play; files taken from the keep store first, the
  tiers after it as the session's `segmentSource` orders them (§7.3), each tier with a
  deadline but the last that can answer, a file failed only when every tier has; kept files served through the mesh only, one session key
  per kept video seeded, one tab seeding at a time. §2 says which stored segments a page
  announces, §6.4 adds the seeding keys, §6.7 what seeding and storage expose. Nothing on
  the wire changes.
- Draft 2026-11-26 (ADR 0112): browsers start without an origin. §6.9 adds a **video room**
  per video, `nfx/1/web/video/` and the manifest's address, its key derived as the stream
  rooms' are, so a page that holds only the signed manifest meets peers before it has the
  hash list; only a session that wants files offers there, and one that serves sends its
  presence out of turn for a newcomer. §6.10 adds the **file channel** `nfx-files/1`, a
  second data channel beside p2p-media-loader's (opened after it, which earlier peers
  ignore): NFX-12 §4's `get`, `data`, `end` and `missing` behind a type byte, with `hello`,
  `cancel`, `busy`, `list`/`have` (renditions held whole or in part) and `beacons`; data in
  messages of at most 16 KiB and never past the peer's `max-message-size`; start-up files
  only, never segments, each capped and verified as over HTTPS; at most 8 open requests in
  each direction and 256 KiB queued per channel; a file sent at most twice per channel,
  counted from its first `data`, then unavailable from that peer there; a `get` queued behind
  another is waiting, not stalled; a node's file requests share its segment budget. `have`
  replaces the origin probe for the levels a page offers, renditions held in part as §6.10
  "Which levels" allows. A server may also serve signed beacons, public ones only (decision
  record 0114), which readers trust as they trust a tell's. §1: a file comes from an origin
  or from peers, at the player's choice, and an origin is optional; start-up files are
  verified the same way over either and never travel over p2p-media-loader. §§2, 6, 6.1, 6.6,
  6.7 and 6.8 follow; §6.5's one negotiation per peer gains its one exception, a video room's
  glare; §7.3's tiers are those of start-up files, and a segment stays p2p-media-loader's.
  (Was: the hash list, playlists and init segments came from an origin only, and rooms needed
  the hash list.) New vectors `file-channel.json` and `file-channel-invalid.json`, and
  `mesh-signal.json` gains `video_rooms`, all pending until the reference implementation adds
  them. NFX-05 §§2 and 6 are amended in place to match.
- Draft 2026-11-27 (spec review of main 93f52f4): §6.6 says how a member of a stream swarm's
  room tells a newcomer it is there (was: nothing, so a newcomer whose key is lower waited for the member's next
  presence, up to 30 s): on a newcomer's `connect`, a member whose key is higher sends its
  own out of turn, a page at most once per 30 s per room. No two `connect`s of a session in
  one room go less than 10 s apart, as NFX-04 §2 admits (nutflixd's 5 s was under it); one due
  sooner waits. §6.2 lets a client stop gathering 300 ms after its first server-reflexive
  candidate, so a STUN server that never answers no longer costs 5 s per side, and lets a
  native client reuse one gathering. Nothing on the wire changes.
- Draft 2026-12-08 (the reference implementation of §§6.9 and 6.10, nutflixd and the player):
  the vectors `file-channel.json` and `file-channel-invalid.json`, their generator
  `filechan.py`, and `mesh-signal.json`'s `video_rooms` are in, so §§6.9 and 6.10 no longer
  call them pending. No rule changes.
- Draft 2026-12-09 (§6.10): a `have` names only renditions whose segments the server also
  serves in their stream rooms, so a page is never offered a rendition whose start-up files
  a server holds but whose segments it does not send. A server that stops serving a file
  whose answer has begun ends that answer with `missing` while the channel stays open; if the
  channel or its connection closes instead, the requester discards the bytes it got.
- Draft 2026-12-14 (§1): a deletion withdraws the hash lists of the revisions it covers from
  trackers and bridges, which drop a swarm only once no hash list they still hold names it.
- Draft 2026-12-28 (§6.10): a requester also refuses a file that begins as a playlist and is not
  listed as one, as every consumer does (NFX-05 §4 as changed that day).
