# The nutflixd control socket, protocol 1

How a local program asks a running `nutflixd` what it holds and tells it what to change.
Decided in [ADR 0113](../decisions/0113-manager-window-and-control-socket.md). This is
not an NFX wire document: it never leaves one machine, and it may change with a `proto`
bump without touching `spec/`.

Status: **built** in `nutflixd run --control` (`crates/nutflixd/src/control/`): the
protocol's types in `proto.rs`, the socket in `server.rs`, the node behind it in
`handler.rs` and `settings.rs`, the flags in `run.rs`. The `wallet` capability (§6) is
reserved, not built. Security reviews: `reviews/2026-12-18-control-transport.md`,
`reviews/2026-12-20-control-handler.md`.

## 1. Transport

- `nutflixd run --control <path>` opens a pathname `AF_UNIX` stream socket at `<path>`.
  Without the flag there is no socket. There is never a TCP listener.
- The socket's directory is created by the node with mode 0700. The node refuses to start
  the socket when the directory is a symlink, is not owned by the node's user, or grants
  anything to group or other. The socket's mode is 0600.
- A node that serves another user (a service account managed by a person's login) names
  that user with `--control-allow-uid <uid>` and a group the user is in with
  `--control-group <group>`. The directory is then 0710 and the socket 0660, both with
  that group: members may reach the socket and list nothing in the directory. The node's
  own user must be in that group too, unless the node runs as root. The node then refuses
  a directory that grants anything to other, write to the group, or anything to another
  group. A non-root uid allowed without `--control-group` could not reach the socket at
  all, so the node refuses to start with that combination.
- With `--control-group` the node also refuses, before it changes anything:
  - a directory in a group that the node's user is not in (neither its effective group nor
    one of its groups), unless the node runs as root. The node could move the directory
    into the named group but never back, so a start that failed part way would leave it
    in the wrong group.
  - a directory with an extended POSIX access ACL: one that names a user or a group, or
    has a mask. In a 0700 directory the mask lets those entries in to nothing; mode 0710
    would open the mask, and let them pass through as the group does. A directory without
    one, the usual case, is not affected, nor is any directory without `--control-group`.
  - a directory with a default ACL (`system.posix_acl_default`): what is made in it would
    take that ACL in place of the modes the node sets. `setfacl -k` removes it.
- The socket's directory is its own. The node refuses one that is its key directory
  (`<state>/creator-keys/`). With `--control-group` it also refuses one that is its state
  directory, its store or its key directory, or any directory above one of them: the
  group's members may pass through it to any name in it they know, and on from there.
  Directories are compared by device and inode, walking up through `..` one directory at a
  time, so no spelling of the path, symlink, `..` or depth hides one. A directory on the way
  that cannot be opened or looked at is refused too: it could be one of them. The store is
  made before this check if it is not there yet.
- The node's state directory (`--state`, or `<store>/.nutflixd`, or `<store>/.nfxd` on a
  store that 0.1.5 made) is its user's alone. With
  `--control` the node makes it mode 0700 if it is not there, and refuses to start when it
  is a symlink, belongs to another user, or grants anything to group or other: `chmod 700`
  it. It writes `node-settings.json`, `kept.json` and `published.json` there mode 0600
  whatever its umask: the mode is set on the open file, which the umask does not change.
  `nutflixd run` without `--control` neither checks the directory nor writes these files,
  so a seeder that runs without the socket is unchanged.
- The node checks the directory, then takes an exclusive lock on `control.lock` in it. The
  lock file is mode 0600 whatever the node's umask, so the next start can open it. A start
  killed between making the file and setting its mode (under a umask such as 0200) leaves
  it 0400 or 0200: the next start opens it for reading, or else for writing, and sets
  0600. One left with no permission at all is refused with its fix: `chmod 600
  control.lock`. A `control.lock` that is not a regular file is refused. With
  the lock held, the node checks the socket's name and removes an old socket file there
  (below), binds, and sets the socket's mode and group. Only then, as its last step, does
  it open the directory to the `--control-group` group (0710 in that group). A start that
  fails or is killed before that step leaves the directory as it was. If the step itself
  fails after the directory has moved into the group, the node puts the group back, and
  if it cannot, its error says so. A second node on the same directory fails to take the
  lock and stops; it never removes the first one's socket or changes the directory.
  `nutflixd run --control` holds the lock until its process exits, past the stop: work a
  stop cut off may still be writing for up to 5 s (§4.10), and no second node takes the
  directory meanwhile.
- A start refused with `--control-group` leaves the directory as it was, so a start
  without the group works only if the directory already passed the checks without one. A
  directory left 0710 by an earlier start with the group is refused without it:
  `chmod 700` it first.
- An old socket file is removed only when it belongs to the node's user and nothing is
  bound to it any more. One that a program still listens on (a program that takes no
  lock) is left in place, and the node refuses to start.
- The node binds in the directory it checked, through that directory's descriptor
  (`/proc/self/fd`), so a directory put at the same path since is never used. Without
  `/proc` mounted it refuses to start the socket.
- On each connection the node reads the peer's credentials. The peer's uid must be the
  node's own, or one named by `--control-allow-uid <uid>` (for a node that runs as a
  service account). Any other peer, a member of the group among them, is closed without
  a reply.
- A client makes the same checks from its side before it sends anything: the directory's
  owner and mode, and that the peer's uid is the socket file's owner. `nutflix-manager`
  is stricter: it connects only to a node of its own user, in a 0700 directory.
- `<path>` is absolute and ends in the socket file's name. A path that ends in `/` or `/.`
  is refused: the node would bind the name before it, and a client could not connect by
  the path as given.
- Two paths must fit `sun_path` (107 bytes on Linux): `<path>` itself, and the path the
  node binds by, `/proc/self/fd/<fd>/<name>`, where `<fd>` is the directory's descriptor
  and `<name>` the socket file's name. When the directory's own path is shorter than
  `/proc/self/fd/<fd>`, the second is the longer, and the file name may have to be
  shorter than the first alone allows.
- At most 4 connections at once. A fifth is closed without a reply.
- Root is not let in unless the node runs as root or `--control-allow-uid 0` says so.

A node on another machine is reached by forwarding the socket, for example
`ssh -N -o StreamLocalBindUnlink=yes -L /run/user/1000/nfx-remote/booth.sock:/run/user/1001/nutflixd/control.sock host`.
The far node sees the uid of the SSH login, so log in as the node's user, or allow that
uid and put it in the `--control-group` group. Make the local directory 0700 yourself:
OpenSSH sets the socket's mode, not the directory's.

## 2. Framing

- A frame is a 4-byte big-endian length followed by that many bytes: one JSON object,
  UTF-8, that names no member twice at any depth. Anything else is not a message.
- The length is 1 to 262144 (256 KiB). Both ends enforce it before they read the body. A
  frame outside it ends the connection; the node first answers `too_large` with id 0.
- Requests on a connection are answered one at a time, in the order they arrive. A client
  sends a request and reads its reply before it sends the next.
- A connection with no request for 30 s is closed; the 30 s do not run while the node
  answers a request. A frame that takes more than 10 s to arrive whole ends the connection.
- The node finishes a request it has started even if the connection ends first; until it
  has, that connection counts against the 4. A `publish` copies and hashes the whole
  package and can take minutes: a client gives it as long as it needs, and one that stopped
  waiting or lost the connection reads the outcome with `publish.status`, naming the
  `attempt` it sent (§4.9).
- An `add` looks for the video for up to 60 s before it answers that nobody seeds it, and
  may take 10 s more to record one it found (§4.7). The library makes one change at a time,
  so a change may first wait for an `add` of each other client: a client waits 5 minutes
  for the reply to a change before it takes the connection for lost.
- More than 20 requests in one second on a connection: `rate_limited`.

## 3. Requests and replies

```json
{"id": 7, "method": "list", "params": {"rev": 41}}
{"id": 7, "result": {"rev": 41, "unchanged": true}}
{"id": 8, "error": {"code": "not_found", "message": "no such video"}}
```

- `id` is an unsigned 32-bit number the client picks; the reply repeats it.
- `params` is an object. A method with no parameters takes `{}` or no `params` at all.
- A reply has exactly one of `result` and `error`, and each is an object. So is every
  record inside a result (a video in `list`, a peer in `sources`): a list of a record's
  fields in order is not this protocol, from either end.
- **The node is strict:** an unknown method is `unknown_method`, and an unknown or
  missing field, or a value of the wrong type, is `bad_request`. `null` is never a value
  of a field: a field is given or left out.
- **No nsec in any field** (ADR 0113). A request with a string anywhere in its `params`
  (in a list, or inside `settings`) that holds the text `nsec1`, in any case, is refused:
  `invalid`, with `field` the parameter it is in (`settings` for a setting). The refusal
  never repeats it. A client makes the same check before it sends. An npub never holds
  `nsec1`: past its own `npub1`, the bech32 alphabet has no `1`.
- **A client is lenient:** it ignores reply fields it does not know, and shows a state it
  does not know as "unknown". This is what lets an older window manage a newer node.
- The first request on a connection must be `hello`. Anything else: `bad_request`.
- An error is `{"code": …, "message": …}`. `message` is fixed text chosen by the node.
  `field`, when present, names the parameter or setting the error is about: one of the
  parameter names of §4 or a setting of §4.5, never any other text. Neither ever repeats a
  value the client sent. A `publish.status` that reports a refused `publish` (§4.9) follows
  the same rules: its `error` and `field` are what that refusal sent, and nothing else.

### Error codes

| Code | Meaning |
|---|---|
| `bad_request` | Not a valid request (shape, type, unknown field, `hello` missing) |
| `unknown_method` | The node does not have this method |
| `unsupported_version` | `hello` named a `proto` the node does not speak |
| `not_found` | No such video, key or page |
| `conflict` | Already so: the video is already held, already paused, a `publish` is running, and so on |
| `invalid` | A value was refused (an address, a relay URL, an npub, a path, a length) |
| `pinned` | The setting, or the video, is fixed by the node's command line |
| `over_cap` | Adding this would pass the storage cap |
| `rate_limited` | Too many requests, or `settings.set` again inside 10 s |
| `too_large` | The frame is over the limit |
| `unavailable` | The node cannot do it now (no relay connected, no node key, restarting) |
| `denied` | The node will not do it (keep a video that breaks NFX-05; delete a published video's files; `shutdown` not allowed) |
| `internal` | The node failed; its stderr has the cause |

## 4. Methods

Classes: **read** changes nothing; **change** alters what the node does; **destructive**
can lose data or stop the node. Every change and destructive request writes one line to
the node's stderr: the method, the outcome, and a video or setting name where there is
one. Never a key, never a peer's address, never a path. A video is written as its
namespace and video id (`nfx:testnet:1:big-buck-bunny`), and only when its address parses
as a video's address; never its creator, which is checked only to be 64 hex digits, as a
secret key in hex is too. Nor is it written when its network or its video id holds a key
as §4.1 tells one (a video id can be a whole nsec): the line then has the method and the
outcome only.

### 4.1 `hello` (read)

```json
{"proto": 1, "client": "nutflix-manager/0.1.0"}
```

`client` is at most 64 characters and is only written to the log, and only when it has
the form `name` or `name/version`: a name of 1 to 32 characters of `a-z`, `0-9` and `-`
that starts with a letter, and a version of 1 to 24 characters of `a-z`, `0-9`, `.`, `+`
and `-`. Any other name is not written. A `client` that holds an nsec (the text `nsec1`, in
any case, as in every field: §3), or 64 hex digits in a row as a key file holds a secret
key, is refused: `invalid`, field `client`. The 64 hex digits are refused here only:
elsewhere hex names things (a creator, an `attempt`). The same test keeps an address that
holds a key out of the log (§4).

```json
{"proto": 1, "version": "0.2.0", "node": "<64 hex>", "caps": ["library", "lookup", "publish", "settings", "shutdown"],
 "pinned": ["relays"], "namespaces": ["nfx:testnet:1"]}
```

- `node` is the node's public key, the one its beacons are signed with. A node started
  without a key leaves it out, and has no `library`, `lookup` or `publish`. Another `node`
  on a new connection is another node: a client sends it no change that was asked for while
  the one before was shown, nor a `lookup`, which its relays would see (§4.6), and does not
  ask it how that one's `publish` went (§4.9). A node that leaves it out cannot be told from
  another: a client takes it for another one on each new connection.
- `caps` names what this node offers. A client uses a method only when its capability is
  listed: `library` (`status`, `list`, `sources`, `routes`, `add`, `pause`, `resume`,
  `remove`), `lookup`, `publish` (`keys`, `key.create`, `publish`,
  `publish.status`), `settings` (`settings.get`, `settings.set`), `shutdown`. `wallet` is
  reserved (§6).
- `pinned` names the settings the command line fixed.
- `namespaces` are the namespaces of the videos the node holds, most used first; a client
  offers the first as the default for `lookup`.

A `hello` the node fails to answer is `internal`, and greets nobody: what follows it is
`bad_request` until a `hello` is answered.

### 4.2 `status` (read)

No parameters. Numbers only, so a program that shows nothing else (a tray icon) never
handles text from the network.

```json
{"downloading": 1, "seeding": 12, "paused": 0, "failed": 0,
 "held_bytes": 48318382080, "cap_bytes": 107374182400,
 "relays": 3, "relays_connected": 3, "seeding_on": true}
```

### 4.3 `list` (read)

```json
{"rev": 41}
{"cursor": "…"}
```

`rev` and `cursor` are optional. The node counts a revision each time anything a `list`
reports changes. When a request without `cursor` carries the current `rev`, the reply is
`{"rev": 41, "unchanged": true}`. Otherwise it is a page:

```json
{"rev": 42, "held_bytes": 48318382080, "cap_bytes": 107374182400,
 "videos": [
  {"a": "38504:<64 hex>:nfx:testnet:1:<video-id>", "title": "Big Buck Bunny",
   "state": "seeding", "paused": false, "reasons": ["downloaded"],
   "size": 276134947, "held": 276134947, "received": 276134947,
   "sent": 828404841, "seeders": 3, "added_at": 1795800000}
 ],
 "next": "…"}
```

- Pages run from the most recently added video. A page holds at most 100 videos, and
  fewer when one more would take the reply past the frame limit (§2), so a page always
  fits. The field limits keep one video's entry under 6 KiB, so every page but the last
  holds at least 40. `next` is absent on the last page; otherwise the client sends it
  back as `cursor`, with no `rev`, for the following page. A cursor the node did not
  make: `invalid`. It carries a tag keyed by a secret the node draws at each start, so a
  cursor from another node, or from before a restart, is refused too.
- A cursor names the last video of its page, not a revision: a video added while a client
  pages shows in its next pass, and one removed is skipped. Every page carries the `rev`
  it was read at. A client keeps the first page's, so a list that changed while it paged
  is read again on its next pass.
- A `rev` holds only on the connection that got it. A node that restarts counts again from
  the start, so a client forgets its `rev` when the connection ends and reads the whole
  list on its first pass over a new one. The node keeps the `rev` of the 16 connections
  that listed most recently; another's next `list` is answered in full.

- `state` is one of `resolving`, `fetching`, `seeding`, `unannounced`, `awaiting_relay`,
  `serving`, `deleted`, `failed`. `detail` says why for `unannounced`, `awaiting_relay`
  and `failed`, in one of these texts and no other (a client may show it as it is, and
  must still accept any text of at most 200 characters from a newer node):

  | `state` | `detail` | When |
  |---|---|---|
  | `unannounced` | `sharing is off` | `seeding` is false: the library's videos are not started |
  | `unannounced` | `not started` | The node runs nothing for it (kept in part, or not started yet) |
  | `unannounced` | `no relay took its beacon` | Its last beacon was not taken by a relay it was due on |
  | `awaiting_relay` | `waiting for an iroh relay` | No iroh relay reached yet, so a beacon would name none |
  | `failed` | `failed; the node's log says why` | Its fetch or seed stopped on an error |

  The cause in full (it may name a path, a relay or a peer) goes to the node's stderr,
  never to a client.
- `paused` is true for a video the user paused; its `state` is then the last one it had.
- `reasons` are NFX-18's: `watched`, `downloaded`, `published`.
- `size` is the bytes of the renditions the node keeps, 0 while it is not known. `held`
  is how many of them are in the store. `received` is what this node fetched from peers
  since it started.
- `sent` is what this node sent of the video to other nodes since it started: the bytes of
  its files and of the iroh collections that name them, counted as each request ends, whole
  or cut short. A file that several of the node's videos share counts for one of them, so
  the others may have sent more than their number says. It covers iroh; what browsers fetch
  from the node (NFX-10) is not in it. A node from before this was counted leaves it out,
  which means not known, not 0.
- `seeders` is how many seeders the node knows for the video, itself not counted.
- `title` is at most 200 characters. The node caps it; a client still treats it as hostile.
- At most 1000 videos in all. A node that holds more reports the 1000 most recently
  added, and its last page says `"truncated": true`. A client stops a pass at 1000 videos
  or 25 pages, whatever a node sends. A pass it had to stop is incomplete: it does not
  keep that pass's `rev`, so its next pass reads from the first page again and is never
  answered `unchanged` for videos it did not get.
- A client starts a pass at most once a second.

### 4.4 `sources` and `routes` (read)

`{"a": "<address>"}` for both.

`sources` says who the bytes came from, by the first 8 hex characters of each peer's id:

```json
{"peers": [{"peer": "9f2c41aa", "bytes": 181403648, "blobs": 212, "open": true}]}
```

`routes` adds how each peer is reached. It carries IP addresses, so a client asks for it
only while its user has an "addresses" switch on, never keeps the answer, and never logs
it:

```json
{"routes": [{"peer": "9f2c41aa", "path": "direct", "addr": "203.0.113.7:41234", "rtt_ms": 38},
            {"peer": "17be0c55", "path": "relay", "addr": "relay.example.org"}]}
```

`path` is `direct`, `relay` or `unknown`.

Both name at most 100 peers. An address the library does not hold: `not_found`. A relay's
URL is the peer's to choose: an `addr` longer than 255 characters is left out.

### 4.5 `settings.get` (read) and `settings.set` (change)

`settings.get` takes no parameters:

```json
{"settings": {"relays": ["wss://relay.example.org"], "iroh_relays": [],
              "cap_bytes": 107374182400, "seeding": true},
 "pinned": ["relays"]}
```

`settings.set` takes `{"settings": {…}}` with any of the four fields; a field left out
keeps its value. The node checks every field, writes the new settings beside the settings
file (synced, not yet in its place), stops its node, starts it again with them, and only
then puts the new file in place of the old. Reply: `{"restarted": true}`. If the new
settings do not start, the old file was never replaced: the node starts again on the old
settings and answers `internal` with `field` `settings`. Nothing changed, and a later
start reads the old settings too. A node that does not start on the old settings either
stops, with an error. Until the restart is done other methods answer `unavailable`.

- The settings file always holds settings a node started on. A node stopped or killed in
  the middle of a restart, before the new file is in place, leaves the old file; its next
  start runs on the old settings. A kill leaves at most a temporary file beside it
  (`.node-settings.json.tmp-…`) that no start reads. A node that started on the new settings but cannot put the file in place
  goes back to the old ones, as when they do not start.
- A relay that cannot be reached is no failed start, here or when the program starts: the
  node keeps trying it, and finds, fetches and announces its videos once it can. The reply is
  `{"restarted": true}` all the same.
- A stop is final (§4.10). From the moment the node stops, a restart under way starts no
  node and puts no file in place: it answers `unavailable` and removes its temporary file.
  One that is already putting its file in place finishes that first, and the node then
  stops on the new settings. A `settings.set` after the stop answers `unavailable`.
- A restart finds the old node's addresses free. Stopping the node closes everything it
  listens on: the origin, the embedded relay and tracker, the STUN responder, the WebRTC
  bridge and the mesh endpoint. The iroh socket closes only once nothing holds the old
  node, so the new node is started once nothing does any more (a read under way, a
  `lookup` up to its 10 s) and every fixed address the command line gave can be bound
  again, waiting at most 15 s. Past that the start goes ahead, and fails if an address is
  still taken, as above. A start that fails part way frees what it bound the same way
  before the old settings start again.

- The settings file is `<state>/node-settings.json`, the node's own. The desktop viewer
  keeps its own `settings.json`, and may be started on the same directory (§4.7): its
  fields mean other things, and its relays are not held to these rules, so neither program
  reads the other's. Without one: no relays, a cap of 20 GiB, seeding on. A file the node
  cannot read as settings, or that holds a value these rules refuse (a relay, more relays
  than a list takes, a URL over 255 characters, a cap outside 1 GiB to 1 PiB), stops the
  node at start with an error that names the file and the setting.
- A change of `cap_bytes` alone is made without a restart: `{"restarted": false}`.
  Settings equal to those in force: `{"restarted": false}`, nothing written.
- A restart waits for no change: while an `add`, `pause`, `resume`, `remove` or `publish`
  runs, `settings.set` answers `unavailable`.
- With `seeding` off the library's videos are neither fetched nor seeded: `list` shows
  each as `unannounced`, detail `sharing is off`, and `add`, `resume` and `publish` answer
  `unavailable`.

- `relays`: 1 to 16 URLs. `wss://` only; a host name or a public IP address; no user info,
  query or fragment; at most 255 characters. `ws://`, `localhost` and non-public addresses
  are refused: over the socket, a relay URL would otherwise make the node send a request
  to any address on this machine or the local network. Non-public means unspecified
  (`0.0.0.0/8`, `::`), loopback, private, link-local, shared (100.64.0.0/10),
  unique-local, multicast or broadcast; an IPv4-mapped IPv6 address is judged as its IPv4
  address. A name is checked before the node connects: for a relay set over the socket,
  the node resolves the name itself for every connection, drops each non-public address,
  and connects only to an address it kept, with the name still used for TLS. No packet
  goes to a refused address, and a name that later resolves to a private one is caught
  too. A node that needs a `ws://` or local relay names it on the command line, which pins
  it; relays from the command line are not checked.
- `iroh_relays`: 0 to 8 URLs, `https://` only, the same rules. iroh resolves and connects
  to these itself, so a name is checked when it is set (every address it resolves to,
  within 5 s, must be public) and each time the node starts (one that fails is left out,
  with a line on stderr); one that moves to a private address in between is not caught.
- `cap_bytes`: 1 GiB to 1 PiB.
- `seeding`: off stops announcing and serving; files stay.
- A pinned field: `pinned`. Any refused value: `invalid`. Both name the setting in `field`.
- `settings.get` reports a pinned field's relays as the command line gave them, but
  without user info, query or fragment, any of which may carry a token:
  `wss://<user>:<password>@relay.example.org/nfx?auth=<token>` is reported as
  `wss://relay.example.org/nfx`. One that is not a URL is left out. A relay that has none
  of them is reported exactly as given.
- One `settings.set` per 10 s: `rate_limited`. Only one that changed the settings, or
  tried to restart on them, counts; a refused one or one that changed nothing does not;
  within 10 s of one that did, every `settings.set` is refused, whatever it asks.
- The store, the state directory and the key files are not settings. Nothing sets them
  after the node starts.

### 4.6 `lookup` (read)

```json
{"npub": "npub1…", "namespace": "nfx:testnet:1", "cursor": "…"}
```

The node asks its relays for that creator's manifests in that namespace, verifies each
(NFX-02), and drops deleted ones. `cursor` is optional and comes from the last reply.

```json
{"videos": [{"a": "38504:…", "title": "…", "published_at": 1795700000, "held": false}],
 "next": "…"}
```

- A page holds at most 100 videos, and fewer when one more would take the reply past the
  frame limit (§2), as in `list`; `next` is absent on the last page. `title` is at most
  200 characters; the node caps it.
- The node reads at most 1000 of the creator's manifests. When its relays may have more,
  every page of that lookup says `"incomplete": true` (absent otherwise): the creator may
  have videos the pages do not show. That is so when the read stops at 1000, and also when
  a relay sent as many of the creator's manifest events as the node asked it for, counting
  those that fail verification: a relay's limit counts them too, so it may hold more it did
  not send. A deletion is read once per address, so deletions never crowd out the manifests
  left. A video shows at the newest revision the node read, the last one read included:
  never at one it read a newer revision of.
- Only an npub is accepted: `npub1` and 58 characters of the bech32 alphabet, lowercase.
  Hex is refused: a pasted secret key would pass for a public key and go out to relays as
  a filter. An nsec is refused as one. Anything else: `invalid`, field `npub`.
- This tells the node's relays which creator the user asked about, as watching does.

### 4.7 `add`, `pause`, `resume` (change)

All take `{"a": "<address>"}`.

- `add` resolves the video, fetches its hash list and playlists, checks its size (every
  rendition) against the cap before any segment is fetched, fetches it, and seeds it, with
  the reason `downloaded`. The reply comes once the fetch has begun and gives the video's
  state then: `{"state": "fetching"}`. The library records it twice: paused once it fits
  the cap, before the node takes it on, and resumed once the fetch has begun. When the first
  record cannot be written, nothing starts: `internal`. When the second cannot, the node
  lets go of the video again, waiting for that no longer than the add's own wait, and the
  reply is `internal`; the video stays in the library, paused, as after a `pause`: `resume`
  starts it, `remove` takes it out, `pause` (after a restart, `remove`) finishes letting go
  of what the node could not, and a restart does not start it. So nothing the node takes on
  is ever left without a record the library can act on. Already held with that reason:
  `conflict`; held for another reason, it gains this one. Over the cap, or 100 videos held
  already: `over_cap`; nothing is evicted to make room. No relay has its manifest:
  `not_found`. No seeder served its hash list within the node's wait (60 s): `unavailable`.
  Its hash list, a playlist, a thumbnail or a subtitle breaks NFX-05: `denied`, at once, as
  every seeder has the same bytes; the node asks none when it has them already. With
  `seeding` off: `unavailable`. The inits and segments are fetched after the reply. One that
  breaks NFX-05 stops the fetch, and the video's `state` is `failed` from then on (§4.3).
- `pause` stops fetching, announcing and seeding one video at once, and the node stops
  serving it from its origin and to browsers. Its iroh-blobs tags are dropped too, but its
  blobs leave the node's blob store only at the next garbage collection (one runs every
  minute): until then a peer that has their hashes (from a beacon published before the
  pause, say) may still fetch them over iroh. It is recorded paused first, so it stays
  paused across a restart. Its files stay in the store. Reply `{}` once the node has let go
  of it. When the node could not let go of all of it, `internal`: the video stays paused,
  and `pause` again finishes that job and no more, so a watch of the video begun meanwhile
  plays on. Paused already, with nothing left to let go of: `conflict`.
  **Known limit:** a pause is by address, but the node serves by revision (the hash list's
  root). While another video the node holds has the same hash list (another address, or
  one the command line names), the origin goes on serving it and its iroh-blobs tags stay,
  so its media stays fetchable after a `pause` that answered `{}`, past any garbage
  collection, until the node lets go of that other video too. Only the paused address's
  own fetch, beacons and browser swarms stop. A pause lets go of the revision the library
  keeps, and so of a watch of that revision. A watch already under way of another revision
  of the same address (a player that resumed an older one) is a hold of its own: it plays
  on, and the node goes on serving that revision to it, until it ends. So does a watch
  begun after the pause. `{}` means the library's revision is let go of, not that nothing
  of the address is served.
- `resume` undoes it: the node starts the video again, then it is recorded resumed. Reply
  `{}`. When the node cannot start it (`unavailable`) or the library cannot record it
  (`internal`), it stays paused. Not paused: `conflict`.
- An address the library does not hold: `not_found`, for `pause`, `resume` and `remove`.
- A video the node's command line names (`--seed`, `--fetch` or `--pull`) is the command
  line's, and the library changes nothing of it: `add` answers `pinned`, and so do `pause`,
  `resume` and `remove` of one the library holds, and `publish` of its address (§4.9). The
  library never stops a job the command line runs, nor deletes the files it serves. This
  holds with `seeding` off too.

The library's `kept.json` is the desktop viewer's list (NFX-18) with two more fields per
video: `reasons`, written when they are not `watched` alone, and `paused`, written when
true. A viewer built from this tree, started on a library's directory, honors both: it
neither fetches nor seeds a paused video and no play of it keeps it again, it makes room
only with videos kept for `watched` alone, and it keeps both fields whenever it writes the
list. It also reads the record of what the node published (`published.json`, §4.8) and
never deletes a file the record names: not when it clears the store at its start, nor when
a play ends or a video is removed. The viewer deletes only files it put in the store itself,
as the end of this section says. While the record is there but cannot be read, or the
files of a video the node published are not known (§4.8), it deletes nothing at all, and
says so on stderr. Before an entry kept for `published` leaves the list (a removal) or makes
way for another revision (a play kept), it adds that entry to the record, as `remove` does
(§4.8); when the record cannot be written, or the entry's hash list cannot be read, the entry
stays as it is, and nothing of it is deleted. **Known limit:** a viewer built before them reads
the list but knows neither field, nor the record. It starts a paused video, and it drops
`reasons` and `paused` from every entry it writes back, which then reads as watched and not
paused. At its start (with relays set) it deletes every file in the store that no entry of
the list names, so the files of a published video removed without its files, which may be
the only copy, are lost. The list carries no version an older build checks, so it cannot
be made to refuse the file without changing its format. Run no older viewer on a library's
directory. The two share `kept.json` and `published.json` only: each keeps its settings in a
file of its own (§4.5).

Both may run at once. Each changes the two files, and deletes files of the store, only while
it holds a lock on the directory: an exclusive `flock` of `library.lock` there (mode 0600,
always empty, made when it is missing and never removed). It reads a file and writes it back
under one hold, and changes only the entry it means to, so neither writes over what the
other wrote meanwhile: a file one recorded published stays recorded, and an entry one removed
or paused is not brought back, nor resumed, by the other's next write. An entry the other
moved to another revision meanwhile is the other's: a removal, a video making room or a change
undone here leaves it as it is. So does a change undone here to one the other published, or
gave a reason of its own, at the very revision this one had put there (a `pause`, a `resume` and a `publish` act on the address,
whichever revision it is at). A deletion reads both
files under the same hold and spares what either names; one that takes longer than a second
lets go of the lock between steps, and each step reads them again. Neither holds it while it
waits for the network or for a job to stop. Whichever finds it held waits, 10 seconds at
most; past that the change is refused (`internal` here, a line on stderr or an error in the
viewer), and nothing is done under the hold it did not get. That undoes nothing: a change that
takes the lock more than once keeps what it did under an earlier hold. A `remove` refused
after it recorded its pause leaves the video in the library, paused, and `remove` again
finishes it (§4.8). The kernel lets go of the lock when its holder ends, however it ends. Neither program refuses to start because the other runs, and each still
shows and seeds what its own list named when it started, with its own changes since. A video
that would make room in the viewer, but was given a reason by the node meanwhile, stays in the
viewer's list as well: the viewer goes on with it as before, or takes it up when it makes the
room as its own node starts, unless the node's user paused it. Then the viewer lets go of it,
and its files stay.
**Known limit:** a viewer built before the lock takes none, so what it writes may still undo
a change made meanwhile (another reason to run none there).

The two files do not name everything `nutflixd` needs: a video that only its command line
names (`--seed`, `--fetch`, `--pull`), one only being watched there, or the library of a node
whose state is in another directory (`--state`; by default `<store>/.nutflixd`). So the viewer
deletes only what it fetched itself. It lists each file it puts in the store in `fetched.txt`,
in its own directory, once the file is in its place: the sha256 and the file's modification
time. It deletes a file only when both are as listed, and only of a video whose hash list it
put there too: a node fetches a video's hash list first, so one that another program had first
loses nothing, not even what the viewer fetched for it. That holds for every deletion of the
viewer's: at the end of a play, for a removal, to make room, and at its start, which clears
what plays left behind when it stopped before they ended. Another program's temporary files
stay as well. A file that the list does not name stays, and so does everything that was in the
store before the viewer started, when the list is missing or cannot be read then: the viewer's
README says how to clear the store by hand. A removal of a video in the shared library that
`nutflixd` fetched takes it off the list, its files stay, and the viewer says so.
**Known limits:** the viewer cannot know that a node came to count on a file after the viewer
fetched it. A video the viewer put in the store first, and that a command line names later (or
one that shares files with it), is still the viewer's to delete. The node may lose a file in
three rare cases as well, since no lock covers what the two write to the store. The node puts a
file there just as the viewer deletes its own of the same name. Or the viewer drops a damaged
hash list of the node's and ends before it has a good one: the one that its next start fetches
counts as the viewer's. Or, on a filesystem without hard links, both put the same file there at
the same moment, and it counts as the viewer's. What is lost comes back only if the node fetches
it again or another program puts it back: files that are in the store again count once the node
is started again. At its start the node tries to fetch each video named with `--fetch` and, with
a key and `seeding` on (§4.5), each one its library keeps whole and has not paused, at the
revision it keeps and only while that is its creator's current one. Of one named with `--pull`
it fetches a file when it is asked for it, and it never fetches one named with `--seed`. Give a
node that seeds from its command line a store of its own. And a viewer built before this
deletes, at its start, every file its two lists do not name.

### 4.8 `remove` (destructive)

```json
{"a": "<address>", "delete_files": false}
```

The node stops the video and forgets it. `delete_files` defaults to false. With true it
also deletes the video's files that no other kept video, and no video the node holds now
(one playing, say), shares. Reply: `{"deleted_bytes": 276134947}`: the bytes of the files
deleted, as the deletion measured them, so a file that stays is not counted; 0 when the
files stayed.

The video is recorded paused first, then the node lets go of it, deletes its files, and
forgets it last. A `remove` cut short answers `internal`: the video stays in the library,
paused, and `remove` again finishes it. A `remove` lets go of the revision the library keeps
as a `pause` does (§4.7): a watch of another revision of the same address, under way or
begun since, plays on and is served until it ends, and `delete_files` leaves its files. A
reply means the library's entry is gone and its revision let go of, not that nothing of the
address is served.

The node keeps a record of what it published, apart from the library
(`<state>/published.json`, beside the library's `kept.json`): each address, and the files
its hash list names. `publish` (§4.9) writes it before it copies those files into the
store, and `remove` never takes anything out of it. `delete_files` is refused with `denied`
for a recorded address, and for a video kept with the reason `published`. A file the
record names is never deleted over the socket, whatever video it belongs to and whatever
reasons that video has now: a video that shares files with a published one loses only its
own, and the shared ones are not counted. That copy may be the only one, and removing a
video and adding it again does not lift the refusal. (`nutflixd` on a terminal can still
delete them.) A video kept with the reason `published` is added to the record (its
address, and the files its hash list names) before anything else of a `remove` without its
files: once it has left the library, the record keeps that protection. So is one kept for
`published` before it moves to another revision (§4.9). When the record cannot be written,
the reply is `internal` and nothing changed. A desktop viewer built from
this tree, started on the library's directory, never deletes a file the record names
either (§4.7). A file there the node cannot read as a record (a JSON object of addresses
and files) stops it at start; one that turns so later makes each change that reads it
(`publish`, and a `remove` with its files or of a video kept for `published`) answer
`internal`, with nothing changed.

Which files a video has is known only from its hash list. When the hash list of a video kept
for `published` cannot be read (it is gone, or damaged), a `remove` without its files still
goes ahead: the record names its root and marks its files unknown. While a video so marked,
or one still kept for `published`, has a hash list that cannot be read, no file is deleted:
`delete_files` answers `internal` and nothing changes, and the viewer deletes nothing either.
Once that hash list is back in the store (publishing the package again puts it there), its
files are spared like any other published file. Each change reads the record from disk, so
what a viewer added since stays, and writes it back under the lock the two share (§4.7), so
neither loses what the other recorded.

### 4.9 `keys` and `publish.status` (read), `key.create` and `publish` (change)

- `keys`: no parameters. Reply `{"keys": ["npub1…"]}`: the creator keys in the node's
  key directory (`<state>/creator-keys/`, mode 0700; each file 0600).
- `key.create`: no parameters. The node makes a key there and replies `{"npub": "npub1…"}`.
  At most 16 keys; past that, `over_cap`. There is no request that returns, imports or
  deletes a key: a key comes in by copying its file into the directory on a terminal.
- A key directory or key file the node cannot use (a key file readable by others, one
  that is not the key its name says): `internal`, with the cause on the node's stderr
  only. A key error names paths, so none of its text reaches a client.
- `publish`:

```json
{"attempt": "<32 hex>", "package": "/home/me/videos/bunny.pkg", "key": "npub1…",
 "title": "Big Buck Bunny", "description": "…", "alt": "…", "tags": ["animation"]}
```

  `attempt` is 16 bytes the client draws at random for this publish, in hex; one the node
  already holds an outcome for: `conflict`. `package` is the absolute path of a directory
  made by `nutflix-package`. The node refuses a path that is not absolute, is not a
  directory, is reached through a symlink at its last component (however the path is
  written: `link/` is `link`), is not owned by the node's user, or is writable by group or
  other, and the same of its `store` directory.
  Inside it the node follows no symbolic link: it opens every entry without following
  one, and refuses the package when any entry is a symbolic link, is not a regular file or
  a directory, or is not owned by the node's user. It checks each file's sha256 against
  the package's hash list as it copies it into its store, so a file that is not what the
  package says (a key file planted there among them) is never kept or served. A file over
  256 MiB is refused over the socket (publish it with `nutflixd publish`). Any of these:
  `invalid`, field `package`, and the store keeps nothing of it but what is said below of
  a failed `publish`. A key the key directory does not hold: `not_found`, field `key`. A
  library of 100 videos that does not hold the address: `over_cap`, and an address the
  node's command line names (§4.7): `pinned`, both before anything is recorded, copied or
  sent. With `seeding` off: `unavailable`.

  The node records the address and the files of the package's hash list (§4.8) before it
  copies any of them, so a `remove` running meanwhile never deletes one. The record only
  grows: a `publish` that fails after that point (a file that is not what the hash list
  says, a manifest that cannot be made, no relay) leaves the address recorded. It then
  copies the files, signs the manifest with the named key, publishes it to its relays, and
  seeds the video with the reason `published`. Reply: `{"a": "38504:…", "relays": 3}`. No
  relay said that it took it: `unavailable`, and one whose answer was lost may have it all
  the same. A `publish` that fails once it began to copy (no relay, a
  file that is not what the hash list says, a manifest that cannot be made) takes the
  files it copied out again, but those a video the library keeps names, or a revision the
  node holds: another fetch may have stored one of them since the copy found it missing.
  While the hash list of such a video is not in the store yet, what it names is not
  known, and the copied files all stay (recorded, as above). They all stay too while the
  record cannot be read, or the files of a video the node published are not known (§4.8),
  as no `remove` deletes anything then. What it takes out it had put there: a file of an
  earlier publication that was missing before is missing again, and the store is as it was.
  The node runs one `publish` at a time; a second while one runs: `conflict`.

  The library keeps the video with the reason `published` only once the package's hash
  list and every file it names are in the store, after the copy: a `publish` that fails
  before that adds no such entry, and so never leaves one whose files are not known.

  A video published again is kept at its new revision, and no longer paused. In the order
  of §4.7: one kept for `published` at another revision is added to the record first, as a
  `remove` adds it (§4.8), its files marked unknown when its hash list cannot be read; one
  held at another revision is recorded paused, and the node lets go of that revision; one
  paused at it already is not let go of again: only what a `pause` could not finish is, so
  a watch of the video begun since plays on. The node then starts the new one, and the
  library records it only then. When the record cannot be written, the node cannot let go
  of the old revision or start the new one, or the library cannot record it, or an `add`
  took the library's last place meanwhile: `internal`. The manifest is out by then (the
  node's stderr says which address went out), its files stay recorded, and the video stays
  as it was, or paused at its old revision; what the node could not let go of then,
  `pause` or `remove` finishes. A video that was not in the library has no entry to pause or
  remove. The node notes what it could not let go of, and tries again at the next `pause` or
  `remove` of any video (one not in the library, too), at the next `publish` that gets as far
  as keeping its video, and once `settings.set` has started the node again. A `publish` that
  fails before that, as with no relay, tries nothing. What fails again stays noted for the next
  of these. No reply says whether it was let go of: a failure is a line on stderr, and until
  one of these succeeds a peer that knows the hashes can still fetch the files. The note is
  lost when `nutflixd` stops, and what it named then stays in the blob store.

  `key` is an npub, as in `lookup` (§4.6); hex is refused. `title` 1 to 200 characters;
  `description` at most 10000; `alt` at most 1000; at most 16 tags of at most 64
  characters.

  Withdrawing a video (NFX-02 §6) is not on the socket: `nutflixd delete` on a terminal.

- `publish.status`: `{"attempt": "<32 hex>"}`. It reports that `publish`:

```json
{"running": true}
{"running": false, "a": "38504:…", "relays": 3}
{"running": false, "error": "invalid", "field": "package"}
```

  `a` and `relays` are what the `publish` replied; `error` and `field` are the error it
  answered, as it was sent (§3): the code, and `field` only as a parameter's name. A reply
  is exactly one of these three forms: running with nothing else, both `a` and `relays`
  with no error, or `error` (with `field` where there is one) with neither of the others. A client refuses any other mix, as it refuses a reply of the
  wrong shape. The node keeps the outcomes of its last 16 attempts until it stops. An attempt
  it does not hold (one it never started, one older than those 16, or one from before the
  node restarted): `not_found`. A client that lost a `publish` reply asks at most once a
  second until `running` is false. On `not_found` it tells its user the outcome is not
  known and that the node's stderr has the cause, if any: it never takes another video in
  `list` for the outcome.

### 4.10 `shutdown` (destructive)

No parameters. The node answers `{}`, then shuts down as it does on SIGTERM. On any stop
the node waits at most 10 s for the requests still running (a `publish` among them), then
cuts them off; such a `publish` has no outcome. A `settings.set` restart is cut off at
once: from the moment the node stops it starts no node and puts no new settings in place
(§4.5). The node waits for it to end before it stops its node, so once the node has
stopped its settings file is the one the next start reads. A `publish` still copying a
package stops at its next file, or its next mebibyte of a large one, and the files it
copied stay in the store: the record (§4.8) names them already, so a `remove` never
deletes them, and a `publish` of the same package later finds them there. The process then
waits at most 5 s more for such work before it exits, and holds the socket's lock until it
does (§1). Allowed only on a node started with `--control-allow-shutdown` (a manager
passes it to a node it starts itself); otherwise `denied`. A node run by a service manager
is stopped there.

## 5. Versions

- `proto` is 1. A node that receives another number answers `unsupported_version`, and
  the error carries `"proto": 1`, so the client can say which side is older.
- New methods, new capabilities, new reply fields and new `state` values do not change
  `proto`. A client finds a method by its capability.
- A change to the meaning of anything that exists, or a new required parameter, bumps
  `proto`.
- Golden vectors (`crates/nutflixd/src/control/vectors.json`) hold every request and reply
  shape. The node and the manager both test against them.

## 6. Reserved: `wallet`

Not built. No wallet exists in this repository, and the money code is locked until M2.1.
This section fixes only what the socket will and will not carry, so that nothing built
before then has to change. It assumes #79 settles that the node is a wallet only and
reaches Lightning through mints.

The wallet lives in the node, in the locked money crate. A window sends intents:

| Method | Class | Purpose |
|---|---|---|
| `wallet.balance` | read | sats per mint, whole numbers |
| `wallet.mints` | read | the mints the node trusts |
| `wallet.history` | read | earned from seeding, spent on playback, deposits, cash-outs |
| `wallet.limits.get` | read | the spend limits in force |
| `wallet.deposit.quote`, `wallet.deposit.status` | change | an amount → a Lightning invoice from a trusted mint; then whether it was paid |
| `wallet.token.receive` | change | swap a pasted token into the wallet, at a trusted mint only (the one request that carries a secret; below) |
| `wallet.cashout.quote`, `wallet.cashout.confirm` | change | the fee, then the payment, **to the one target set on the command line** |

`wallet.token.receive` is the one request that carries a secret into the node: an ecash
token the user pasted into the window. The node swaps it at once, so the pasted copy is
spent. A compromised window could keep the token instead of sending it, but it held the
token already. No reply carries a token, the seed or a key.

**Never on the socket**, only on a terminal (`nutflixd wallet …`): setting the cash-out
target; adding, removing or trusting a mint; changing a limit; sending a token; paying
any other invoice; showing or restoring the seed. A compromised window can then add
money and can send it to the owner's own target, and nothing else.

A window cannot tell a socket forwarded from another machine from a local one, so it
counts as local only the node it started itself. On any other socket it ignores the
`wallet` capability until its user turns it on for that socket: a compromised node could
show its own invoice as a deposit.
