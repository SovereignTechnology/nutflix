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
  new file is staged beside the old one, the daemon stopped and started on the new
  settings, and the file put in place only then; if that start fails, the staged file is
  dropped and the daemon started on the old settings. If that fails too, the node stops
  with an error (`broken`). A restart is not begun while a change runs (`busy`), and every
  request that needs the daemon meanwhile answers `unavailable`. (Independent review, M1
  and L1.)
- **Pinned settings stay pinned.** `--relay` and `--iroh-relay` fix theirs: `settings.set`
  answers `pinned`, and `settings.get` reports the command line's values without user
  info, query or fragment (independent review, I7).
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
- **A relay's text never reaches the client.** The daemon's state strings may quote a
  relay; `list` sends one of five fixed `detail` texts instead, and the client still treats
  `detail` as hostile (§4.3; independent review, L5).
- **A slow relay holds what it holds.** An `add` waits at most 60 s, a `lookup` 10 s; a
  slow `publish` holds the daemon for its length (the library's lock only while it records
  and keeps), and a stop cuts it off after 10 s (`run::DRAIN`), so the server's drain is
  bounded.

### Hostile manifest text

- **Titles are capped and addresses parsed.** `list` takes titles through the library's
  `bounded` (200 characters) and lists only addresses that parse as video addresses;
  `lookup` titles are capped the same way and its manifests verified (NFX-02). `detail` is
  one of five fixed texts. `hello`'s namespaces come from parsed addresses, at most 100.
- **A page always fits a frame.** `page_at` stops a `list` page before `MAX_FRAME - 2048`
  bytes, with one video at least. Test: `a_page_always_fits_a_frame_and_a_list_past_its_limit_is_cut`
  encodes a page of the largest entries the limits allow.

### Path handling in `publish`

- **The package is opened once and read through its descriptor.** `package::inspect`
  refuses a path that is not absolute, opens it `O_DIRECTORY | O_NOFOLLOW`, and checks
  that it and its `store` directory belong to the node's user and are not writable by
  group or other (the `store` check: independent review, I2). Every later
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
  the package. On any refusal after the copy began, and on a failed signature or no
  relay, the files the import added are taken out again but those a kept video or a held
  revision names (`Library::forget_added`; independent review, I3). A copy cut off by a
  stop leaves them, recorded. A full library is refused before anything is recorded or
  copied.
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
  directory, the store or the key directory or any directory above one of them (follow-up
  4; independent review, L4). The state directory must be the user's alone (L3).
- **A stop is bounded.** `Served::shutdown` stops the server, waits at most 10 s for the
  requests running, cuts off a `publish` still copying and aborts the rest, then stops the
  daemon; the process waits at most 5 s more for work off the runtime, and holds
  `control.lock` until it exits (independent review, L2).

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

## Independent review (2026-12-20)

A second reader reviewed the handler branch by reading the code; it ran nothing. It found
one Medium, six Low and seven Info. Each was checked against the code before any change,
and each held. The library's `53f2618` was merged in first (`a21aa2a`, no file changed);
the fixes are in `05286ba`.

| # | Finding | Severity | Resolution |
|---|---|---|---|
| M1 | **A `settings.set` restart could fail twice and stop the node.** The new daemon started right after the old one's `shutdown`, which never stopped the WebRTC bridge: its UDP socket closed only when the `Bridge` dropped, after every `Arc<Daemon>` was gone, and `main.rs` held one across each 2 s tick, a `lookup` up to 10 s. iroh's socket closes only then too. With a fixed `--bridge` or `--iroh-bind`, the start and the rollback both met `EADDRINUSE`, and the node stopped. | Medium | **Fixed.** `Bridge::shutdown` and `Mesh::shutdown` abort and await their task, so their sockets are closed when `Daemon::shutdown` returns (the origin, tracker, embedded relay and STUN tasks already were). The handler then waits, at most `RELEASE_WAIT` (15 s), until nothing holds the old daemon and every fixed address of the command line binds again (`Manager::settle`), and does the same after a failed start before the rollback. `main.rs` takes the daemon inside its tick only. Tests: `a_restart_binds_the_same_fixed_ports_again` (iroh, tracker, bridge, STUN and origin on fixed ports, the old daemon held a second into the restart); `settings_the_node_would_not_start_on_are_undone`, now on fixed ports with the embedded relay's. |
| L1 | **The settings file took the new settings before they were known to start.** A crash, a kill or a drain cut-off between the save and the rollback's write left untried settings as the ones the next start reads. | Low | **Fixed.** `keep::stage` writes and syncs the new file beside the old; `Staged::commit` renames it into place only after the new daemon started, and a dropped one is removed. A failed start drops it; a failed rename sends the node back to the old settings. The file a start reads always holds settings a node started on (`control.md` §4.5). Tests: `a_restart_cut_off_before_its_node_started_leaves_the_old_settings` (the call dropped while the restart waits, then a new manager boots on the old file); the rollback test asserts the file was never written; `a_file_written_is_its_owner_s_alone_and_a_staged_one_waits_for_its_commit`. |
| L2 | **A stop did not cut off a `publish` copying a package.** `run.rs` aborted only the server task; the copy runs in `spawn_blocking`, and the runtime's drop waited for all of it, while the socket was gone and `control.lock` released. | Low | **Fixed.** On the drain's timeout `Served::shutdown` calls `Manager::cut_off`; `package::import` looks at the flag before each file and every 1 MiB of one (`ImportError::Cut`) and leaves what it copied, which the record already names (`control.md` §4.10). `main` builds its runtime and shuts it down with a 5 s bound. `run --control` keeps a copy of the lock's descriptor in a static never dropped, so the lock is held until the process exits. Tests: `a_store_open_to_others_is_refused_and_a_cut_copy_takes_nothing`, `a_file_is_read_a_chunk_at_a_time_until_it_is_cut_off`. |
| L3 | **`<state>` and its files took the umask** (0755, 0644). | Low | **Fixed.** `write_atomic` creates its file 0600, so `settings.json`, `kept.json` and `published.json` are (the desktop's files too). With `--control` the state directory is made 0700, and one that is a symlink, another user's, or open to group or other is refused with `chmod 700` (`private::dir`), as the control directory is. Chosen over a warning: nothing but the user has a reason to read the keys, library and record there. `run` without `--control` neither checks nor writes there, so live seeders are unchanged. Tests: the publish test reads 0700 and 0600; `the_state_is_the_user_s_alone_and_a_pinned_relay_echoes_no_token`; the binary test refuses `--state` 0755 before it serves. |
| L4 | **`apart` refused only the same directory.** With `--control-group`, a socket directory above the state directory, the store or the key directory was accepted, and opening it 0710 let the group pass through toward them. | Low | **Fixed.** With a group, a socket directory that is, or is above, any of the three is refused, compared by device and inode while walking up `..`; the store is made before the check, so a socket directory not there yet is above none. Test: `the_socket_has_a_directory_of_its_own` (parents, a `..` spelling, a symlink, the store itself, a path not made yet). |
| L5 | **`list` sent the daemon's error text as `detail`.** `Unannounced`, `AwaitingRelay` and `Failed` carried `e.to_string()`, cut at 200 characters. | Low | **Fixed.** `proto::detail` holds the five texts a node sends, one per cause, listed in `control.md` §4.3; the cause stays on stderr. Test: `a_detail_is_one_of_the_fixed_texts_and_never_the_cause`. |
| L6 | **Blocking I/O on the runtime, some under the library's std mutex.** `record_published` serialised and synced the record under it; `keep_published` read the store on a runtime thread; the settings were saved on one. | Low | **Fixed** for those three. `record_published` copies the record under a short lock, writes it in `spawn_blocking`, and installs it after; `keep_published` reads the store in `spawn_blocking` and saves through `Library::commit_off` (change a copy, save it off the runtime, install it); settings are saved, staged and committed in `spawn_blocking`. All hold the library's change lock throughout, so the record's order and "recorded before copied" stand. **Follow-up:** `add`, `pause`, `resume` and `remove` still save `kept.json` under the std lock on the runtime (`Library::commit`, the library branch's code, #171). |
| I1 | A `publish` log line gave the full address; a 63-character video id could be an nsec. | Info | **Fixed.** It logs the short form the server logs (`server::address`): ` <namespace>:<video-id>`, or nothing when either part could hold a key. |
| I2 | `inspect` checked the package directory's owner and mode, not its `store`'s. | Info | **Fixed.** The same checks on `store`. Tests: the unit test above (0775 and 0757 refused) and the publish test (a `store` 0775 is `invalid`). |
| I3 | **A failed `publish` could delete a file a kept video counts on.** `added` came from `has()` before the write; a fetch storing the same file in between, then a relay failure, and `forget` deleted it. | Info | **Fixed.** `import` no longer takes anything out; it returns what it added. `Library::forget_added`, under the change lock and off the runtime, removes only those no kept video's hash list and no revision the node holds names, and removes nothing while one of those hash lists is not in the store. Test: `a_failed_publish_takes_out_only_what_no_kept_video_names`. Left: a fetch the command line started whose manifest is not resolved yet is not counted. |
| I4 | The list cursor's tag is a truncated keyed hash. | Info | **Accepted.** As H8: a forged cursor only moves a client within its own list. |
| I5 | `Config::public_relays` defaults to unchecked. | Info | **Follow-up.** Inverting the default changes the desktop crate's `Config`; the handler sets it for every relay set over the socket, the one untrusted source today. |
| I6 | The iroh relay check uses the system resolver, not iroh's. | Info | **Accepted**, as H5: iroh resolves the name itself and takes no resolver; the check at set and at each start is what can be done from outside. |
| I7 | `settings.get` echoed pinned command-line relays verbatim, user info and query included. | Info | **Fixed.** `settings::shown` reports them without user info, query or fragment, and leaves out one that is not a URL; one with none of them is reported as given. Tests: `a_relay_from_the_command_line_is_shown_without_what_may_carry_a_token`, `the_state_is_the_user_s_alone_and_a_pinned_relay_echoes_no_token`. |
| — | The daemon dials the direct addresses beacons carry (outside this diff). | — | **Follow-up**, unchanged here: it is the daemon's behaviour for every node, with or without `--control`, and predates the socket. |

The test gaps the review named, as given to this round:

| Gap | Closed by |
|---|---|
| A restart with fixed ports | `a_restart_binds_the_same_fixed_ports_again`; the rollback test on fixed ports |
| A crash between the save and the start | `a_restart_cut_off_before_its_node_started_leaves_the_old_settings` (the call dropped mid-restart; a kill leaves at most an unread temporary file) |
| Cancelling an import | `a_store_open_to_others_is_refused_and_a_cut_copy_takes_nothing`, `a_file_is_read_a_chunk_at_a_time_until_it_is_cut_off`. Open: a stop during a real copy, end to end (it needs a copy that outlasts the 10 s drain). |
| `store/` mode refused | the package unit test; the publish test over the socket |
| State directory 0700, files 0600 | the keep, handler and publish tests; the binary test's refusal |
| `apart` refusing an ancestor | `the_socket_has_a_directory_of_its_own` |
| Fixed detail texts | `a_detail_is_one_of_the_fixed_texts_and_never_the_cause` |
| `forget` sparing a kept file | `a_failed_publish_takes_out_only_what_no_kept_video_names` |
| A pinned relay echoed without user info | the settings and handler tests of I7 |

## Checks

These ran in a disposable VM on `05286ba` (the independent review's fixes), from `crates/`,
as one gate: RESULT PASS.

- `cargo fmt --all --check`: clean.
- `cargo clippy -p nutflixd -p nfx-node --all-targets --locked -- -D warnings`: clean.
- `cargo test --locked -p nutflixd --lib`: 158 passed, 0 failed.
- `cargo test --locked -p nutflixd --test daemon`: 42 passed, 0 failed.
- `cargo test --locked -p nutflixd --test control` (new): 7 passed, 0 failed.
- `cargo test --locked -p nfx-node --lib relay_class`: 9 passed, 0 failed.
- `cargo test --locked -p nfx-node --test lookup_answer --test nostr_relays --test scoped_relay`:
  3, 5 and 7 passed, 0 failed.
- `cargo test --locked -p nfx-proto --test vectors`: 33 passed, 0 failed.
- `manager/check.sh --no-deny`: fmt, both clippy runs and 104 tests (84 and 20) passed.
- The desktop crate (`crates/desktop`, which uses `keep::write_atomic` and
  `Daemon::shutdown`), in its own VM: `cargo fmt --check`, `cargo clippy --locked
  --all-targets -- -D warnings` clean, `cargo test --locked` 12 passed.

The VMs run the tests as root. The lock test runs itself again as an unprivileged user
when it is root, so the modes root opens anyway (0200, none at all) are tested too; a
separate run with `--show-output` showed that neither it nor the default-ACL test skipped
itself.

## After the library's review rounds 2 to 6 (2026-12-21)

The library's rounds 2 to 6 were merged in (`9dc026b`). Round 6 drops the library's copy of
the published record (each change reads `published.json` from disk, as a viewer sharing the
directory may add to it) and adds `files_unknown`: while a published root's files are not
known, nothing is deleted. Round 2 adds videos the command line names (`pinned`). Where one
of these met a handler rule, the library's rule won. What changed in the handler, and why:

| Change | Why |
|---|---|
| `record_published` reads the record from disk and writes it back in `spawn_blocking`, under the change lock. | The cached copy is gone (round 6). L6's "copies the record under a short lock, installs it after" no longer applies: nothing is installed. |
| `publish` of an address the command line names answers `pinned`, before anything is recorded, copied or sent; `keep_published` refuses it too (`Library::pinned`, `LibraryError::Pinned`). | Round 2: the library never stops a command-line job. A move off another revision would have released one. |
| With `seeding` off the library still learns which videos the command line names. | `configure` sets them; the handler called it only with seeding on, so a node started with seeding off let `pause` and `remove` touch them. |
| A failed `publish` takes nothing back out while the record cannot be read or a published root's files are not known (`Library::forget_added`). | Round 6: no deletion while what was published is not known. |
| `keep_published` records a revision kept for `published` before it moves off it (its root, files unknown, when its hash list is gone); when that cannot be written, nothing changes. | The library records a video kept for `published` before it leaves `kept.json`. A move to another revision skipped that, so the old revision's files lost their protection. |
| `keep_published` over a video paused at another revision lets go only of what its pause left (`Daemon::release_leftovers`); a failed release of the new revision after a failed record is left for a pause or a removal. | Round 4: a pause tried again never ends a watch begun since. A full release of the old revision ended such a watch. |

A video is kept for `published` only once its hash list and every file it names are in the
store (`keep_published` checks, off the runtime, under the change lock), so a `publish` that
fails before that leaves no such entry; this was so already and is now tested. Handler
`remove` maps the library's refusal while files are unknown to `internal`, with nothing
changed.

Tests: `a_video_is_kept_published_only_whole_here_and_its_revision_before_recorded`,
`a_publish_over_a_paused_video_leaves_a_newer_watch_alive` (daemon),
`a_failed_publish_takes_nothing_out_while_published_files_are_unknown` (library),
`a_video_the_command_line_names_is_pinned_with_sharing_off_too`,
`a_removal_with_files_changes_nothing_while_published_files_are_unknown` (handler), and a
node seeding the published address from its command line in
`a_package_is_published_over_the_socket_once_per_attempt`.

## The pull request's first review (2026-12-21)

Each finding was checked against the code before any change, and each held.

| # | Finding | Severity | Resolution |
|---|---|---|---|
| R1 | **Two owners of one settings file.** The node kept `<state>/settings.json`. The desktop viewer keeps a `settings.json` of its own, and may run on the library's directory: each would misread the other's. The node refused the viewer's fields at start; the viewer would hand relays set over the socket to its own node without the public-only rule. | Major | **Fixed.** The node's file is `node-settings.json`. `kept.json` and `published.json` stay shared on purpose; no other name is (the viewer's `history.json`, `node.key` and `store/` are none of the node's, and the node's `creator-keys/` none of the viewer's). The handler was never released, so nothing moves. Test: `a_viewer_s_settings_file_beside_the_node_s_is_left_alone`. |
| R2 | **A stop did not end a restart under way.** `Served::shutdown` aborted the listener's task, not the request's: a restart past the 10 s drain could start a node and put its settings in place after the stop returned. | Major | **Fixed.** `Manager::stop` marks the node stopping before the drain. From then a restart starts no node (a start under way is dropped, as a failed one is), puts no file in place, and answers `unavailable`; its waits (`settle`, an iroh relay's name) end at once. `Manager::shutdown` waits for the `settings.set` under way to end, then stops the daemon. A restart already putting its file in place finishes first. Test: `a_stop_during_a_restart_starts_nothing_and_leaves_the_old_settings`. |
| R3 | **The mode given to `open` takes the umask.** Under umask 0400 a settings, library or record file was made 0200, which its owner cannot read, and the next start failed. Key files too. | Minor | **Fixed.** `keep::stage` and the key files set 0600 on the open file before they write. Test: `a_file_is_its_owner_s_alone_under_any_umask` (umasks 0400, 0200, 0600 and 0777, in a child that runs it alone). |
| R4 | **`apart`'s walk grew its path.** It added `/..` at each step, so a deep path met `ENAMETOOLONG`; the walk then said "not above", and a grouped socket directory above the store was taken. | Minor | **Fixed.** Each step opens `..` of the directory held (`O_PATH`), and any error refuses a socket given to a group. Test: `a_deep_store_is_found_below_and_what_cannot_be_looked_at_is_refused` (a 4080-byte store path; a symlink loop). |
| R5 | **A second `Bridge::shutdown` could return before the socket closed.** | Minor | **Fixed.** The task stays behind an async lock until it is seen to end: a call that comes meanwhile waits, and one after returns at once. Test: `every_shutdown_returns_with_the_socket_closed`. |
| R6 | Test URLs held password- and token-shaped text; a stored `cap_bytes` outside the socket's bounds was taken at start; the gate's manager path above was given from the wrong directory. | Minor | **Fixed.** The test values are made at run time. `Stored::load` refuses a cap outside 1 GiB to 1 PiB, and more relays or longer URLs than the socket takes. The path is `manager/check.sh`. |

The note that a viewer built before the library's round 6 refuses a record with
`files_unknown` is answered, not changed: no viewer that reads `published.json` has been
released.

## The pull request's second review (2026-12-21)

Each finding was checked against the code before any change. All held but the last, which is
answered.

| # | Finding | Severity | Resolution |
|---|---|---|---|
| S1 | **Two writers of one record.** The node and a viewer on its directory each read `published.json`, added to it and wrote it back, with nothing between them: a viewer with an older copy could write over the mark that a root's files are unknown, and a deletion could then take the only copy of a published video. Found on checking: `kept.json` had the same race and a worse one, as each program wrote its whole list from memory. An entry the other had removed came back, and a pause was undone. | Major | **Fixed.** Both hold a lock on the directory (`library.lock`, `nutflixd::shared::Held`) from a file's read to its write, and each write changes only its own entry in what the file says then (`library::change_kept`). A deletion reads both files and deletes under one hold, in steps of a second, each reading them again. The wait is 10 s at most; then the change is refused, and nothing is done under the hold it did not get (what it did under an earlier one stays: T4). `control.md` §4.7 says what is left: an older viewer takes no lock, and a viewer's sweep at its start knows nothing of videos only `nutflixd`'s command line names. |
| S2 | **The startup report could end the node.** `main` took the first daemon after the socket was already served; a `settings.set` that came at once left it none to report ("the node did not start"), or was itself held up by the report's hold on that daemon. | Major | **Fixed.** The report runs before any request is served (`Served::start_with`), and `main` keeps no hold on the first daemon. |
| S3 | **A stop during the way back to the old settings answered `internal`.** | Minor | **Fixed.** Any stop that cuts a restart off answers `unavailable` (§4.10), and no node is started after it. |
| S4 | **`Bridge::is_running` read not running while a shutdown was only waiting its turn, or running after one was asked for.** | Minor | **Fixed.** It says whether the task has ended or a shutdown was asked for, and waits for no lock. |
| S5 | A handler test left its scratch directory behind. | Low | **Fixed.** |
| S6 | An iroh endpoint made by a start that a stop cuts off is dropped, not closed. | Low | **Left.** It goes as a failed start's does. No later start runs in that process, and its exit frees the sockets; a peer that connected in that window waits out its idle timeout. |

Tests: `one_holds_it_at_a_time_and_a_waiter_gets_it_once_it_is_free`,
`a_wait_ends_and_what_cannot_be_locked_is_refused_at_once`,
`the_file_there_now_is_the_one_locked` (the lock);
`a_deletion_in_steps_goes_on_and_spares_what_it_is_told_meanwhile`,
`an_undone_change_touches_only_the_entries_it_names` (keep);
`a_viewer_s_older_copy_of_the_record_never_replaces_what_a_removal_wrote`,
`what_a_viewer_changed_in_the_list_since_stays_changed`,
`a_change_that_cannot_have_the_lock_changes_nothing` (library);
`what_a_node_changed_in_the_list_since_stays_changed`,
`an_undone_keep_leaves_what_a_node_did_meanwhile` (desktop);
`a_stop_on_the_way_back_to_the_old_settings_answers_unavailable` (handler);
`the_first_node_is_reported_before_any_request_is_served` (control); and
`every_shutdown_returns_with_the_socket_closed` (bridge), extended.

## The pull request's third review (2026-12-22)

Four findings, each checked against the code first; all held. T1 to T3 come from the lock and
the shared list of the second review. The other paths of the viewer and the library were then
read for the same two shapes, state read before the lock and an undo written from an older
copy: T5 to T7.

| # | Finding | Severity | Resolution |
|---|---|---|---|
| T1 | **The lock file was opened for reading.** On NFS an exclusive `flock` is a write lock of the file's bytes, and is refused (`EBADF`) on a descriptor open for reading only: every change would fail there, and so would `control.lock`. | Major | **Fixed.** It is opened for writing, and for reading only where writing is refused (a lock left 0400, a file system mounted read-only) or where it is no regular file, which is then refused. Test: `one_holds_it_at_a_time_and_a_waiter_gets_it_once_it_is_free` checks how it is open. Not run on NFS. |
| T2 | **A keep that failed put back the videos that were to make room.** They left `kept.json` before the node was asked to keep the new one; the undo put them back from the copy read before, so one the node's user had paused or removed meanwhile came back, unpaused. | Minor | **Fixed.** They leave the list only once the node has the new one, so a keep that fails has nothing of theirs to undo. A full list is the exception: they leave first, since the list can take no other entry, and that stands. The undo of the entry itself is a function of its own (`Kept::undo` since the fourth review). Tests: `a_keep_the_node_refuses_takes_nothing_off_the_list`, `an_undone_keep_leaves_what_a_node_did_meanwhile`. |
| T3 | **The viewer's removal took the entry of its address, at whatever revision.** One published over the socket after the viewer read its list was dropped, and not started again at the node's next start. | Minor | **Fixed.** It takes the revision it read alone, checked under the lock; so does its cleanup. Test: `a_revision_a_node_published_since_is_not_this_viewer_s_to_remove`. |
| T4 | **"Nothing has changed" was said of every refusal.** A `remove` takes the lock more than once: refused at a later hold, its pause is recorded already. | Minor | **Fixed** in `control.md` §4.7, S1 above and the code's comments and error text. |
| T5 | Found on reading: the library's `remove` had T3's shape; and an `add` that came to nothing removed the entry of its address, though it may have replaced one a viewer kept. | Minor | **Fixed.** `remove` takes its own revision. `add` puts back what was there. Tests: `a_revision_a_viewer_moved_an_entry_to_stays_the_viewer_s`, `an_undo_keeps_what_another_program_did_since_in_every_case`. |
| T6 | Found on reading: a play kept in the viewer replaced a revision a node had added or published since the viewer read its list; and an entry the node had published since at the viewer's own revision was not known here as published, so a removal did not record its files. | Minor | **Fixed.** Such a play is not kept, and says why. What the file says of the entry counts as well as the list here. Test: that of T3. |
| T7 | Found on reading: a failed publish asked which revisions the node holds before it waited for the lock, so files of one it came to hold meanwhile could be taken out; and a publish did not record a published revision a viewer had put in the entry's place since. | Minor | **Fixed.** Both are read under the lock. No test of their own. |

## The pull request's fourth review (2026-12-22)

Four findings, each checked against the code first; all held.

| # | Finding | Severity | Resolution |
|---|---|---|---|
| U1 | **The undo of a keep could undo a publish.** The viewer put a newer revision in the place of an older one, and its node could not keep it; a node had published that newer revision meanwhile. The undo put the older one back and gave it the reason `published`. | Major | **Fixed.** `Kept::undo` makes the change again on a copy of the list before it, to know what it wrote. An entry that is no longer that, but for a pause or a later watch, is the other program's and stays, whether or not there was one before. Comparing the reasons alone would not do: one kept for `published` before gains none when it is published again. Tests: `an_undo_keeps_what_another_program_did_since_in_every_case` (five entries before, by seven things done since, by a change that writes the entry paused or not), `an_undone_keep_leaves_the_revision_a_node_published_meanwhile`. |
| U2 | **Room that could not be made was not tried again.** The keep done, the videos to make room could not be taken off the list (no lock, or no write): it stayed over the cap until the next keep or start. | Minor | **Fixed.** The viewer notes the cap the list is over and makes the room at the next end of a play or removal, from the list as it is then, sparing a video that plays or is being watched. The keep stands. Test: `room_that_could_not_be_made_is_made_at_the_end_of_a_play`. |
| U3 | **A failed publish could take out a hash list it had put back.** The record marks a removed video's files unknown until its hash list is back in the store. A publish brought it back and failed, and the cleanup took it out, so that nothing could be deleted again. | Minor | **Fixed.** The cleanup spares that hash list and what it names. It does not spare every file the record names: a publish records its own files before it copies them, so nothing would ever be taken out. Test: `a_failed_publish_takes_nothing_out_while_published_files_are_unknown`, extended. |
| U4 | **A removal forgot a revision it had not let go of.** A publish starts the new revision, cannot record it and cannot let go of it; the library notes it. A removal let go of the revision of the entry and dropped the note. The node had it noted too, but forgets when `settings.set` starts it again: the new revision's blobs stayed for a peer that knows their hashes. | Minor | **Fixed.** The library notes every such revision, not one for each address, and a removal, a pause and a publish let go of each; a resume keeps the note of the others. Test: `a_pause_and_a_removal_let_go_of_what_a_failed_publish_left` (the note made by hand, the node started again). |

Found on reading: an `add` that replaces an entry a viewer kept for `published` at another
revision now records that one first, as a publish does. No test of its own.

## The pull request's fifth review (2026-12-22)

Five findings, none Major, each checked against the code first.

| # | Finding | Severity | Resolution |
|---|---|---|---|
| V1 | **A publish within the second of the viewer's write could be undone.** When the entry had the reason `published` already, only its time told the publish from the viewer's own write. In the case described its `kept_at` differs too; it does not when the node was started again since a viewer kept that revision in part. | Minor | **Fixed.** A publish is always later than the entry it replaces, by a second when the clock has not moved. Test: `a_publish_in_the_same_second_is_not_undone_by_a_viewer`. |
| V2 | **A watch between a keep and its undo reads as a publish**, so the failed keep stays. Marked unverified by the reviewer. | Minor | **Not reached, not changed.** A viewer holds its list from the keep to the undo, and a second viewer on the directory gets no node (the blob store admits one), so it can watch nothing. Were it reached, keeping the entry is the safer mistake; the code says so. |
| V3 | **A failed publish takes out a file it put back for an earlier publication** that had lost it. | Minor | **Said in `control.md` §4.9, not changed.** The store is as it was before, and nothing that was there goes. To spare every file the record named before would keep the files of a publish that failed twice: its first try recorded them, and nothing could delete them again. |
| V4 | **A first publish neither recorded nor let go of was only logged.** No entry was there to pause or remove, and a node started again forgets what it had left to do. | Minor | **Fixed.** It is noted as any other is; the next publish, pause or removal of any video tries again (W1), or the node once `settings.set` has started it again. Tests: `a_first_publish_neither_recorded_nor_let_go_of_is_finished_by_the_next_change`, `a_pause_and_a_removal_let_go_of_what_a_failed_publish_left`. |
| V5 | **Making room, the viewer stopped its own job for a video that stayed in the list** since a node had given it a reason. Its files were safe. | Trivial | **Fixed.** Only what left the list is let go of; one that stays keeps its reason in the viewer's list too, and makes no room any more. Test: `what_a_node_changed_in_the_list_since_stays_changed`, extended. |

## The follow-up pull request's first review (2026-12-22)

Four findings, none Major, on two points, each checked against the code first; both held.

| # | Finding | Severity | Resolution |
|---|---|---|---|
| W1 | **`control.md` promised that V4's release is finished, "whatever that call answers".** A `publish` that fails before it keeps its video (no key, no relay) never reaches it, and one that is tried can fail again, which no reply says. | Minor | **Said in `control.md` §4.9, not changed.** It names the calls that try again, and says that a failure is on stderr alone and that the note is lost when nutflixd stops. A `publish` that tried first could fail in the same way, so the promise would still not hold. |
| W2 | **A video that stays in the list as the viewer makes room (V5) was not seeded when the room was made at a start** or a settings change: the node had been started without it, and its tag was dropped. And a pause the node's user had given it was not taken over, so the viewer shared it, or did once it started its node again. | Minor | **Fixed.** The viewer's node takes it up at once, unless it is paused: then the node lets go of it, its files stay, and it is not started the next time. When it cannot let go of it: X2. Test: `a_video_that_stays_as_room_is_made_is_shared_unless_it_is_paused`. No test makes that release fail. |

## The follow-up pull request's second review (2026-12-22)

Two findings, none Major, each checked against the code first; both held.

| # | Finding | Severity | Resolution |
|---|---|---|---|
| X1 | **A video that stays as the viewer makes room (W2) took over the reasons and the pause of the entry in `kept.json`, but not whether it is kept in part, its renditions or its size.** One the viewer had kept in part and a node had completed since was still taken for a partial one, so the viewer did not seed it until its next start, and its old size counted as the viewer made room again. | Minor | **Fixed.** The viewer takes the entry over as the file has it, which is what it reads at its next start. The test of W2 has such a video now. |
| X2 | **W2 said that what the node could not let go of "is tried again", not when.** | Minor | **Said here, not changed.** Room made at the end of a play or at a removal: at the next of either (`retry_pending`). A video being watched at that moment waits for the one after. Room made as the viewer's node starts, or at a settings change: at the next of those (`settle`). Until then a paused video is neither announced nor started, but its tag stays, so a peer that knows its hashes can still fetch it. |
