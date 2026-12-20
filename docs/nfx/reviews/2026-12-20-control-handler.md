# Review: the control socket's handler and `run --control` (`df11432..` working tree, 2026-12-20)

- **Scope:** the working tree on `nutflixd/135-control-handler`, on top of the library
  (`df11432`), not yet committed. Updated after the library's review round 1 (`35fdb6e`)
  was merged in: the handler's own published record gave way to the library's, and the
  sections below say how it stands now.
  - `crates/nutflixd/src/control/handler.rs` (new): the node behind the socket, every
    method of `docs/nfx/control.md` §4.
  - `crates/nutflixd/src/control/settings.rs` (new): the settings file and what a relay
    set over the socket may be.
  - `crates/nutflixd/src/control/run.rs` (new) and `main.rs`: `nutflixd run --control`,
    `--control-allow-uid`, `--control-group`, `--control-allow-shutdown`; the process made
    non-dumpable.
  - `crates/nutflixd/src/package.rs`: `inspect`, the checks of a package, and `import`,
    its copy into the store.
  - `crates/nutflixd/src/library.rs`: `root`, `has_room_for`, `keep_published`.
  - `crates/nfx-node/src/relay_class.rs`, `lookup.rs` and `daemon.rs`: relays set over the
    socket reached at public addresses only.
  - The five CodeRabbit round 4 follow-ups to the transport (`server.rs`, `private.rs`).
  - Measured against `control.md` §1 to §4, as this change leaves it.
- **Threat model:**
  - **A client of the node's own uid** can read the user's files and stop the node anyway.
    It must still not make the node act outside the user's authority: send requests to
    this machine or its networks, read a file the socket does not name, or delete a file
    of a video the node published.
  - **A client of another uid** (`--control-allow-uid`, a manager in front of a service
    account) has only what the socket gives: it must learn no path, key or file of the
    node's user from a reply, and must not reach a file of that user the protocol does not
    name.
  - **A hostile relay** (one the user set, or one the node finds) sends any text, any
    timing, and a name that resolves anywhere.
  - **Hostile manifest text**: titles, descriptions and addresses from the network reach
    the client through `list` and `lookup`.
  - **A hostile package**: the directory a `publish` names may hold anything its owner put
    there.
- **Method:** `differential-review` over the new handler and its calls into the library,
  the daemon, the key directory and the store, and `sharp-edges` over `Config`'s new
  `public_relays` and the `Handler` boundary. The code was read end to end against
  `control.md`; each refusal path was traced to what the client is sent. The written
  self-review is not independent: it was made by the change's author, so a second reader
  is still owed.
- **Verdict:** no High.
  - Fixed in the working tree: two Medium and one Low.
  - Left, with reasons: two Low and five Info.

## Findings

| # | Finding | Severity | Resolution |
|---|---|---|---|
| H1 | **The lookup answerer reached a socket-set relay at any address.** `Daemon::start` made the NFX-17 answerer with `Answerer::start`, whose nostr-sdk client uses the default WebSocket transport. A relay set over the socket was checked on the node's main client only; the answerer, which connects to the same relays, resolved the name and connected wherever it pointed. A client could so make the node open a connection, and send a WebSocket upgrade, to `127.0.0.1` or the LAN, by naming a relay whose DNS answers with such an address. | Medium | **Fixed.** `Answerer::start_with` builds its client on the node's `RelayClasses` transport, and the daemon uses it whenever `public_relays` is set. Every client of the node's relays now goes through the same check. Test: `a_relay_set_over_the_socket_is_never_reached_at_a_private_address` (`tests/control.rs`): a TCP listener on loopback counts no connection from a started node, the answerer among its clients, and counts some once the same relay comes from the command line. |
| H2 | **A publish that went out could be answered `over_cap`.** `publish` checks for a place in the library (`has_room_for`) before it sends; an `add` running beside it may take the last place before `keep_published`. Its `Full` then went out as `over_cap`, which `control.md` defines as refused before anything is sent: the client would tell its user nothing was published while the manifest was on the relays and in the record. | Medium | **Fixed.** A failure after the relays took the manifest answers `internal`; stderr says which address went out and why it is not kept. The library's record has held the address and its files since before the copy, so they are still never deleted over the socket. No test: it needs an `add` to finish inside one `publish`, between two lines. |
| H3 | **A peer's relay URL went out as it came.** `routes` reports each peer's home relay URL, which the remote peer chooses, of any length. 100 long ones could take the reply past the frame limit, and the client would be told `internal` for that video's routes. | Low | **Fixed.** An address longer than `limit::URL` (255) is left out, never cut. No test: it needs an iroh peer with a crafted relay URL. |
| H4 | **A relay set over the socket on an IPv6-only network.** `is_public` refuses NAT64 (`64:ff9b::/96`). Behind DNS64 a relay's name resolves to such addresses only, so a relay set over the socket is never reached there. | Low | **Left.** `is_public` is shared with the relay classifier, and judging NAT64 by its embedded IPv4 address is a separate decision. Such a network names its relays on the command line. |
| H5 | **An iroh relay is checked at set and at start only.** iroh resolves and connects to it itself; a name that moves to a private address while the node runs is followed. | Low | **Left, stated in `control.md` §4.5.** The check at each start leaves out a relay whose name no longer resolves to public addresses only. Closing the gap needs iroh to take a resolver, which it does not. |
| H6 | **A read may finish on a stopped daemon.** A read takes the daemon running at its start; a `settings.set` restart may stop it before the read ends. The read then answers from a stopped node: empty sources, or `unavailable` from `lookup`. | Info | **Left.** Nothing is written through it; the next request sees the new daemon. Changes hold the daemon (`busy`), and a restart waits for none of them. |
| H7 | **A package file is read whole into memory.** `import` reads each file before it hashes and stores it: up to 256 MiB for one file, one `publish` at a time. | Info | **Left.** Bounded, and a client of the node's own uid can make it use more by other means. A file over 256 MiB is refused over the socket. |
| H8 | **The list cursor's tag is a keyed hash, not a MAC.** It is SHA-256 of a per-run random key and the cursor's body, cut to 8 bytes. | Info | **Left.** Cut to 8 bytes the hash gives no state to extend, and a forged cursor gains nothing: it only says where a page of the client's own list starts. The tag is there so a cursor from another node or run is `invalid`, as §4.3 says. |
| H9 | **`settings.set` refusals are not rate limited.** Only a call that wrote the settings counts toward the 10 s limit, so a client may send refused ones, each of which may make the node resolve up to 8 names (5 s each). | Info | **Left.** The `setting` lock makes them one at a time, and the rate check is now the first thing after it: within 10 s of a write nothing is resolved at all. |
| H10 | **A publish that fails is recorded all the same.** The address and its files go into the library's record before the copy, and the record only grows: a package refused at the copy (a file that does not hash to its name), a manifest that cannot be made, or no relay leaves the address recorded, and its files are then never deleted over the socket. | Info | **Left.** Recording first is what keeps a `remove` from deleting a file between the copy and the record without a lock of the handler's. The cost falls on the creator's own address under a key this node holds; a terminal can still delete the files. |

## Checked and found sound

### A client of the node's own uid

- **Every change goes through the library, one at a time.** `add`, `pause`, `resume`,
  `remove`, a `publish`'s record and its keep all hold the library's change lock for their
  length. `publish` records the address and the files of the package's hash list
  (`Library::record_published`) before `package::import` copies any of them, so a `remove`
  either ended before the record (and the copy puts back what it deleted) or spares them.
- **A published video's files are never deleted over the socket.** The library's `remove`
  with `delete_files` is `denied` for an address in the record and for a video kept with
  the reason `published`, and spares every file the record names whatever video it is of: a
  video that shares files with a published one loses only its own. The handler adds no rule
  of its own. A record that is not a JSON object of the right shape stops the node at start
  (`Library::open`); it is never taken for an empty one (`[{}]` included).
- **Keeping what was published follows the library's record order.** `keep_published`
  records a video held at another revision paused first and lets go of that revision, then
  starts the new one, and records it only once the node took it on; when it cannot be
  recorded the node lets go of it again. Each step renews the video's lifecycle, and a
  failed release is left in `unreleased` for a pause or a removal to finish.
- **Settings are applied by a restart that cannot leave the node without settings.** The
  new file is written, the daemon stopped and started on it; if that start fails, the old
  file is written back and the daemon started on it. If that fails too, the node stops
  with an error (`broken`). A restart is not begun while a change runs (`busy`), and every
  request that needs the daemon meanwhile answers `unavailable`.
- **Pinned settings stay pinned.** `--relay` and `--iroh-relay` fix theirs: `settings.set`
  answers `pinned`, and `settings.get` reports the command line's values.
- **One `publish` at a time, each attempt once.** The running attempt and the last 16
  outcomes are held under one lock; a second `publish` while one runs, or one whose
  attempt has an outcome, is `conflict`. The outcome is recorded by a guard, so a
  `publish` that panics is kept as `internal`. The server checks an error-free status
  against `PublishStatusOk`'s three forms before it sends it (follow-up 2).
- **No key leaves the node.** No method returns, imports or deletes a key. `key.create`
  holds a lock from its count to its key, and refuses at 16 with `over_cap`.

### A client of another uid

- **No path, key or file name reaches a client.** Every `KeyDir` call runs under
  `spawn_blocking`; its error, which names paths, is logged and answered `internal` with no
  field. Library refusals go out as their code and field only (`from_library`); a relay's
  text (`LibraryError::Unavailable`) is never sent. The server rebuilds every refusal from
  its code (transport review, C1), so this holds even for a handler mistake. Test: a key
  file left readable by others is answered with a two-member `error` that holds none of the
  state directory's path, `creator-keys`, `.key`, `/`, `mode` or `chmod`.
- **A `publish` reaches only what a package may hold.** See below; a client of another uid
  cannot make a directory of the node's user, so it can publish only what that user made.
  It can still publish any such package under any key the node holds: the authority an
  allowed uid is given.

### A hostile relay

- **A relay set over the socket is reached at public addresses only, on every
  connection.** The transport resolves the name itself, drops every address that is not
  public (an IPv4-mapped one judged as its IPv4 address), connects only to one it kept,
  and checks the address the connection reached before it sends anything. A proxy is
  refused for such a relay. The node's main client and its lookup answerer both use it
  (H1). Command-line relays stay unchecked. Tests: `relay_class`'s
  `a_relay_that_must_be_public_is_never_reached_at_an_address_that_is_not` (loopback by
  address, by `localhost` and as `::ffff:127.0.0.1`, with and without a proxy; not one
  byte is accepted) and the daemon-level test of H1.
- **A relay URL is refused before it is stored.** `settings::checked`: `wss://` or
  `https://` only, no user info, query or fragment, no `?`, `#` or `@` anywhere, no
  whitespace, and a public address or a name other than `localhost` and `*.localhost`. A
  settings file that holds anything else stops the node at start.
- **A relay's text reaches the client only as a `detail`.** The daemon's state strings may
  quote a relay; `list` caps `detail` at 200 characters, and the client treats it as
  hostile (§4.3).
- **A slow relay holds what it holds.** An `add` waits at most 60 s, a `lookup` 10 s; a
  slow `publish` holds the daemon for its length (the library's lock only while it records
  and keeps), and a stop cuts it off after 10 s (`run::DRAIN`), so the server's drain is
  bounded.

### Hostile manifest text

- **Titles are capped and addresses parsed.** `list` takes titles through the library's
  `bounded` (200 characters) and lists only addresses that parse as video addresses;
  `lookup` titles are capped the same way and its manifests verified (NFX-02). `detail` is
  capped at 200 characters. `hello`'s namespaces come from parsed addresses, at most 100.
- **A page always fits a frame.** `page_at` stops a `list` page before `MAX_FRAME - 2048`
  bytes, with one video at least. Test: `a_page_always_fits_a_frame_and_a_list_past_its_limit_is_cut`
  encodes a page of the largest entries the limits allow.

### Path handling in `publish`

- **The package is opened once and read through its descriptor.** `package::inspect`
  refuses a path that is not absolute, opens it `O_DIRECTORY | O_NOFOLLOW`, and checks
  that it belongs to the node's user and is not writable by group or other. Every later
  open is relative to that descriptor or the `store` directory's, never by path; the
  `store` directory `inspect` checked is held open for `import` to copy from.
- **Every entry is checked before anything is read.** In the package and in its `store`,
  each entry must be a regular file or a directory of the node's user, never a symlink
  (`entries_are_plain`, at most 2^18 entries). A file is opened `O_NOFOLLOW | O_NONBLOCK`,
  checked again on its descriptor (regular, owner, size), and read to at most its declared
  size. Only `nfx.json` and names that are a sha256 are ever opened, so a key file or any
  other file in the directory is never read.
- **What is kept is what the hash list says.** The hash list is checked against the root
  and the video (`HashList::verify`), and a file over 256 MiB refused, before anything is
  recorded; each file is stored by `put_verified`, which hashes it, and a mismatch refuses
  the package. Every file the import added is taken out again on any refusal after it
  (`forget`), and on a failed signature or no relay. A full library is refused before
  anything is recorded or copied.
- **Each refusal is `invalid`, field `package`.** Its reason goes to stderr only. Tests: a
  relative path, a missing directory, a symlinked `store`, a group-writable directory.

### `run --control`

- **The process is non-dumpable** from the start of `run` (`PR_SET_DUMPABLE` 0, through
  rustix): no core file, and no other process of its user may `ptrace` it or read its
  memory and most of `/proc/<pid>`. The keys it loads are among what that protects.
- **The flags refuse what cannot work before anything is served.** A `--control-…` flag
  without `--control`, a uid that is not a number, a group not in `/etc/group` and not a
  number, and a non-root uid allowed without a group are refused; the socket is never
  made. The socket's directory may not be the key directory, nor, with a group, the state
  directory (follow-up 4).
- **A stop is bounded.** `Served::shutdown` stops the server, waits at most 10 s for the
  requests running, aborts the rest, then stops the daemon.

### Follow-ups from the transport's CodeRabbit round 4

1. A repeated `hello` whose handler panics, or whose reply cannot be encoded, clears
   `greeted` on both paths. Test: `a_hello_again_that_fails_ungreets_the_connection`.
2. An error-free `publish.status` is replayed only when it reads as `PublishStatusOk`;
   anything else is `internal`. Test: the extended
   `a_replayed_publish_refusal_says_no_more_than_the_refusal_did`.
3. A grouped control directory with a default ACL is refused. Test: the extended
   `a_directory_with_an_acl_beyond_its_mode_is_not_given_to_a_group`.
4. The key directory and a grouped control directory must be apart; the same directory is
   refused (`run::apart`). Test: `the_socket_has_a_directory_of_its_own`.
5. A `control.lock` left 0400 or 0200 by a start killed before its chmod is opened again
   (read-only, else write-only) and set 0600; one with no permission is refused with
   `chmod 600`; one that is not a regular file is refused. Test: the extended
   `a_lock_made_under_umask_0200_opens_again`.

## Checks

These ran in a disposable VM on the working tree, from `crates/`, as one gate: RESULT PASS.

- `cargo fmt --all --check`: clean.
- `cargo clippy -p nutflixd -p nfx-node --all-targets --locked -- -D warnings`: clean.
- `cargo test --locked -p nutflixd --lib`: 146 passed, 0 failed.
- `cargo test --locked -p nutflixd --test daemon`: 42 passed, 0 failed.
- `cargo test --locked -p nutflixd --test control` (new): 6 passed, 0 failed.
- `cargo test --locked -p nfx-node --lib relay_class`: 9 passed, 0 failed.
- `cargo test --locked -p nfx-node --test lookup_answer`: 3 passed, 0 failed.
- `cargo test --locked -p nfx-proto --test vectors`: 33 passed, 0 failed.
- `crates/manager/check.sh --no-deny`: fmt, both clippy runs and 104 tests passed.

The VMs run the tests as root. The lock test runs itself again as an unprivileged user
when it is root, so the modes root opens anyway (0200, none at all) are tested too; a
separate run with `--show-output` showed that neither it nor the default-ACL test skipped
itself.
