# Independent review: the control socket transport (`377b550..375af42`, 2026-12-18)

- **Scope:** one commit on `nutflixd/135-control-transport`, not yet pushed.
  - `crates/nutflixd/src/control/server.rs` (new): the node's end of the socket.
  - `crates/nutflixd/src/private.rs` (new): the private directory check.
  - `KeyDir::open` moved onto `private::dir`.
  - Small changes to `control/mod.rs`, `lib.rs` and `Cargo.toml`.
  - Measured against `docs/nfx/control.md` §1 to §3 and the logging rule of §4. The methods'
    own rules are out of scope; nothing starts the server yet.
  - The `Handler` trait boundary was reviewed: what a handler can get wrong because of how
    the server hands it requests and passes its answers on.
- **Threat model:**
  - Another local user gets nothing: no connection, no listing, no swap of the socket or
    the lock.
  - A client of an allowed uid is untrusted input: hostile frames, slow or flooding
    clients, a disconnect at any point.
  - The node never sends a secret or echoes input in an error.
  - A compromised window may use every method, but must not stall or crash the node.
- **Method:** `differential-review` (new code on a local trust boundary, with git history for
  the moved key directory check) and `sharp-edges` (the `Options` and `Handler` API).
  The code was read end to end, and the crate's unit tests were run (below).
- **Verdict:** no High.
  - Fixed in the working tree, with a test each: three Medium and three Low.
  - Fixed without a test (reason in its row): one Low.
  - Left, with reasons: two Low and three Info.

Line numbers are those of `375af42`.

## Findings

| # | Finding | Severity | Resolution |
|---|---|---|---|
| C1 | **A handler's refusal went out as the handler wrote it** (`server.rs:506`, `Err(e) => Reply::err_with(id, e)`). In `ErrorBody`, `message` and `field` are free strings, `proto` takes any number, and `code` may be `Unknown`. A handler can write `message: format!("no such video {a}")`, or put a relay URL, a package path or a pasted key in `field`, and the node sends it straight back. That breaks §3: "Neither ever repeats a value the client sent". The server kept that rule for its own errors and left it to every handler for the rest. | Medium | **Fixed.** `refusal()` rebuilds every handler error from its code. `message` is the code's fixed text. `field` is kept only when it is a name: 1 to 32 bytes of `a-z` and `_`, which no key, address, URL, path or npub is. `proto` is dropped. `unknown` and `unsupported_version` from a handler become `internal`. A handler's own fixed text ("no such video") becomes the code's ("not found"); the window shows the code's words anyway. The `Handler` docs say so. Tests: `a_refusal_carries_its_code_s_own_words_and_a_field_only_by_name`, `a_field_is_sent_only_when_it_is_a_name`. |
| C2 | **A change's log line printed the client's `a` as it came** (`server.rs:517`, `:520`). Before the line is written, `a` is checked only for length (1 to 512 bytes, `proto.rs:978`), and the line is written whatever the outcome. The creator key files hold the secret as 64 hex characters, and the window refuses only text that starts with `nsec1`. So a user who pastes a key into the window's address box puts `control: add <secret>: invalid` on the node's stderr, which a service manager keeps in its journal. §4: "Never a key." | Medium | **Fixed.** The address is logged only when it parses as a video address (`parse_a_tag`): kind 38504, a 64-hex creator, a namespace and a video id. Anything else leaves the line with the method and the outcome only. `publish`'s address goes through the same check. Test: `a_log_line_carries_only_what_is_safe_to_print`. It checks that a hex key, an nsec and a forged second line are not logged. |
| C3 | **The directory checked was not the directory used** (`server.rs:163`). `private::dir` returns the directory open, "work relative to it", and `bind` dropped that. The lock (`:165`), the stale-socket removal (`:180`), chmod and chown (`:200`) and `Drop` (`:285`) each walked the path again. See (a) and (b) below. | Medium | **Fixed.** The listener keeps the checked directory open. Everything but `bind` works relative to it: the lock (`O_NOFOLLOW`, `O_NONBLOCK`), the stale check and unlink, chmod, chown (no follow) and `Drop`. Linux has no `bindat`, so `bind` alone takes the path; then the socket must be found in the checked directory, or the bind is refused. Tests: `a_node_removes_only_its_own_socket_when_its_directory_was_replaced`, and a symlinked lock in `it_refuses_a_place_that_is_not_private`. Both fail on `375af42`. |
| C4 | **A `--control-group` of -1 opened the directory to the wrong group** (`private.rs:69`, `:78`). `fchown` reads gid 4294967295 as "leave unchanged". The directory stayed in its own group, the user's, and was then made 0710, and the socket 0660 in that group. The named group, and the user it was meant for, got nothing. The user's own group could reach the socket, where the uid check closed each connection. | Low | **Fixed.** Refused. This also keeps -1 away from the new `Gid::from_raw`, which asserts against it in debug builds. Test: `a_group_of_minus_one_is_refused_and_nothing_is_opened`. |
| C5 | **A stop did not always win over a request already waiting** (`server.rs:362`). An unbiased `select!` polls ready branches in random order. A client that had pipelined a request behind the one being answered at the stop had it begun half the time, against "closed at once". A slow pipelined request, such as a `publish`, then held the stop for its whole length. | Low | **Fixed.** `biased;`, with the stop first. Test: `a_stop_wins_over_a_request_that_came_after_it`. It fails about half the time on `375af42`. |
| C6 | **A `shutdown` was dropped when its client left before the answer** (`server.rs:383`). A failed send returned before the node was told to quit, though the log already said `control: shutdown: ok`. For a client that sends `shutdown` and closes, a script for example, whether the node stopped depended on timing. The module promises that a request begun is finished. | Low | **Fixed.** The node is told whether or not the answer got through. Test: `a_shutdown_is_carried_out_when_its_client_leaves_before_the_answer`. |
| L1 | **The drain loop spins on accept errors** (`server.rs:266`). After a stop, an `accept()` error is dropped and retried at once. At the descriptor limit (`EMFILE`) the listener stays readable, so the loop spins on a core until every running request has ended, and a `publish` can take minutes. The main loop sleeps 100 ms in this case. | Low | **Fixed** with that same sleep. No regression test: it would have to lower the process's descriptor limit, which breaks the tests running beside it. |
| L2 | **Per-connection limits reset on reconnect.** The 20-per-second limit is per connection, as §2 says, so a client that reconnects gets a fresh budget. Each connection's `hello` writes a log line, and so does each change. An allowed client can therefore drive the handler (two calls at a time, the slot limit) and the log without bound. Under a journal's rate limit, real lines are then dropped. The limit also bounds handler calls, not the server's own work: a refused request is still read whole (up to 256 KiB) and parsed for its id. | Low | **Left.** A node-wide budget is a change to §2. A client of the node's own uid can stop the node outright anyway; this matters for a node that serves another user. |
| L3 | **Capabilities are not enforced by the server** (`server.rs:473`). The server answers `hello` with the handler's `caps`, then forwards every call that parses. A handler that forgets the check runs `publish` or `lookup` on a node without a key. | Low | **Left.** §4.1 does not say what such a call is answered (`unavailable` fits). That is a spec decision first. |
| I1 | **A handler call has no deadline from the server**, as §2 intends. A call that never ends holds one of the two connections for good, and `serve()` never returns. | Info | **Documented** on `Handler`: every wait on the network is the handler's to bound. |
| I2 | **`Handler::hello` runs inside the connection's task** (`server.rs:455`), unlike `call`. A panic there closes the connection without a reply. Its slot comes back as the task unwinds. | Info | **Left.** Harmless. |
| I3 | **`docs/nfx/control.md` still says** "Status: design. Nothing here is built yet". | Info | **Left** for the change that wires `run --control`. |

### C3 in detail

(a) **`Drop` could remove another node's socket, with no attacker involved.**
- Node A runs. Its control directory is moved, or deleted and made again: by a cleaner of
  temporary files, or by a manager that remakes its run directory.
- Node B starts. It takes the new directory's lock and binds.
- A stops. Its `Drop` removes B's socket by path.
- B keeps running with no socket. The lock did not prevent this: it belongs to a
  directory, and the path now names another one.

(b) **A writable parent turned the steps into a race.** The spec checks only the socket's
own directory, so a parent that another user can write to is allowed. That user could swap
the directory between the check and each later step:
- The lock was opened through a symlink. `O_CREAT` makes an empty file wherever it points.
- The stale-socket removal could unlink a socket named `control.sock` in another directory
  of the node's user.
- `set_permissions(0o660)` follows symlinks. With `--control-group`, winning the race
  between `lchown` and the second chmod made a file of that user's choosing readable and
  writable by its group.

**What remains.** A swap after `bind` cannot be prevented by any node. A client's checks
(§1) reject a directory with the wrong owner or mode, and a peer whose uid is not the
socket file's owner. They do not prove that the client reached the node it meant to: another
node of the same user can bind at that path, in a directory that passes the checks, and
the client then connects to it and sends `hello`.

## Checked and found sound

- **Directory modes.**
  - Without a group: 0700, and the socket 0600.
  - With one: 0710 and 0660, both in that group.
  - Refused: a directory open to others, one writable by its group, and one open to
    another group.
  - A private directory moves into the group by `fchown` on the open directory, before it
    is opened to the group. A user who is not in the group is refused (`EPERM`); root may
    name any group.
- **The window between `bind` and chmod.** The socket starts at 0777 less the umask. In a
  0700 directory no one else can reach it. In a 0710 directory only the group can, and the
  uid check closes those connections.
- **The lock.**
  - It is taken before any old socket is removed, and is never removed itself.
  - It is 0600, out of the group's reach.
  - A second node on the same directory stops without touching the first's socket.
- **The peer check.**
  - `SO_PEERCRED` is read on every connection, before a slot is taken. A refused peer
    costs an accept and a close, and holds nothing.
  - Root is let in only when the node is root or names uid 0.
  - The group alone lets no one in.
  - `--control-allow-uid` for another user without a group is refused.
- **Frames.**
  - The length is checked before the body is allocated: 256 KiB at most, on each of two
    connections.
  - The idle limit runs only until a frame's first byte, and never while a request is
    answered. A frame's 10 s run from its first byte.
  - A reply's write has 10 s.
  - Nesting is bounded by serde_json's depth limit. Duplicate members are refused at every
    depth.
- **Slots.**
  - A slot is held until its connection's task ends, and that task waits for its
    request's task.
  - A slot comes back on a panic (as the task unwinds), a disconnect or a stop.
  - At most two handler calls run at once, even across reconnects.
  - `serve()` returns once both slots are back. Until then it closes new connections.
- **`hello` first.**
  - Anything before a valid `hello` is `bad_request`, an unknown method included.
  - A refused `hello` greets nobody.
  - The handler never sees `hello` or `shutdown`.
  - `shutdown` is the operator's flag to give, whatever the handler lists.
- **The server's own errors** carry fixed text and no client value. An unreadable request
  is answered with id 0.
- **The `hello` log line** carries printable ASCII only, no quotes, at most 64 characters.
  Since round 1 (below), only a name of the form `name/version`.
- **`KeyDir::open` on `private::dir`.** The checks are unchanged: open with
  `NOFOLLOW | DIRECTORY`, the owner, and `mode & 0o077`.

## Checks

These ran in a disposable VM, on the working tree with the fixes above, from `crates/`:
- `cargo fmt --all --check`: clean.
- `cargo clippy -p nutflixd --all-targets --locked -- -D warnings`: clean.
- `cargo test --locked -p nutflixd --lib`: 73 passed, 0 failed. That count includes the six
  new tests and the two extended ones.

The VM's tests may run as root, so each test whose outcome differs for root checks for it.
The new tests do not depend on the user they run as.

## CodeRabbit round 1

CodeRabbit reviewed `63d5479` (the fixes above, merged with main). Each finding was checked
against the code; all nine held and are fixed in the working tree. Line numbers are those of
`63d5479`.

| # | Finding | Resolution |
|---|---|---|
| R1 | **A refused second start changed the directory** (`server.rs:180`). `private::dir` moved the directory into the group and made it 0710 before the lock was tried. A second node that named a group, refused by the lock, left a running node's 0700 directory at 0710 in its group, and that node then could not start again with its own options. | **Fixed.** `private::dir` is now two steps: `private::open` creates the directory if it is missing, opens it and checks it, and changes nothing of one that is there; `Private::grant` checks it again as it is then and moves it into the group. `bind` takes the lock between the two. Tests: `a_second_node_refused_leaves_the_directory_as_it_was`, `open_changes_nothing_and_grant_checks_again`. |
| R2 | **A `hello` too large to send still greeted** (`server.rs:510`). The connection was marked greeted before the reply was built. A handler whose `hello` result passed the frame limit had it answered `internal`, and the next request was served. | **Fixed.** The reply is encoded first. Only one that goes out as it is greets the connection and writes the `hello` log line; otherwise the client is told `internal` and stays ungreeted. Test: `a_hello_too_large_to_send_greets_nobody`. |
| R3 | **A change's log line could say `ok` for a reply of `internal`** (`server.rs:545`). The outcome was read from the handler's result before it was normalized: a result that is not an object, and a refusal rewritten to `internal`, were logged as the handler gave them. | **Fixed.** The request's task builds the reply as the client is told it (`reply_to`) and logs from that (`change_line`), so the line is still written when the client has gone. A result too large for one frame is logged as `internal` too, as `send` answers it. Test: `a_change_is_logged_as_the_client_is_told_it`. |
| R4 | **A `hello` client name could carry a key to the log** (architecture). The name was checked for length only and filtered for printable characters, so an nsec (63 characters) or a key in hex (64) reached stderr. ADR 0113: an nsec in any field is refused. | **Fixed.** `Call::check`, which both ends run, refuses a `client` that holds `nsec1` (in either case) or 64 hex digits in a row: `invalid`, field `client`. The log writes a name only when it has the form `name/version` (1 to 32 and 1 to 24 characters), so no part can hold a whole key; any other name is not written. `control.md` §4.1 says so, with two new refused vectors. Tests: `a_client_name_that_holds_a_key_is_refused`, `hello_comes_first_and_names_a_version_the_node_speaks`, `a_log_line_carries_only_what_is_safe_to_print`, `every_refused_vector_is_refused_with_its_code`. |
| R5 | **The bind went by the path** (architecture and `server.rs:212`). If the directory was replaced between the check and `bind`, the socket was made in the replacement. The check after `bind` refused to serve it, but `Drop` removes only in the directory held, so the socket file was left behind there. | **Fixed.** The socket is bound at `/proc/self/fd/<dir>/<name>`, which leads to the directory held whatever is at its path. Before that, the node checks that this entry is the directory held (same device and inode), and refuses without `/proc` or when the name does not fit `sun_path` this way. The check after `bind` stays: it makes sure that what is chmodded and chowned next is the socket just made. Test: `the_socket_is_made_in_the_directory_held`. The refusal of a name too long for the `/proc` path has no test: it needs a directory path shorter than the scratch directories allow. |
| R6 | **An old socket was removed by its file type alone** (`server.rs:201`). The lock shows that no node holds the directory, not that nothing listens on the socket: a program that takes no lock lost its name. | **Fixed.** A socket file is removed only when it belongs to the node's user and nothing is bound to it: a datagram `connect` to it is refused with `ECONNREFUSED`. That asks the kernel without reaching the listener and never waits. Anything else, a socket of any type still bound among it, is left in place and the start is refused. Test: `a_socket_something_still_listens_on_is_never_removed`. |
| R7 | **`O_NOFOLLOW` checks only the last component** (`private.rs:39`). `link/.` or `link/` opened the directory behind a symlink named `link`, and the checks then passed on it. Not a regression: `KeyDir::open` used the same flags before. | **Fixed.** The parent is opened (`O_PATH`), and the last component is made with `mkdirat` and opened with `openat`, `O_NOFOLLOW | O_DIRECTORY`, whatever the path's spelling. A path that does not end in a name (`/`, `..`) is refused. Test: `it_refuses_what_is_open_linked_or_not_a_directory` (`link`, `link/.` and `link/`). |
| R8 | **A refusal's `field` passed by its shape** (`server.rs:579`). Any 1 to 32 of `a-z` and `_` went out, so a handler that put the client's value in `field` (`bunny`) sent it back. | **Fixed.** `field` goes out only when it is in `proto::FIELDS`: the parameters of the methods and the settings. A test holds the list equal to the names the request vectors carry. Tests: `fields_are_the_parameters_and_settings_the_requests_carry`, `a_field_is_sent_only_when_the_protocol_names_it`, `a_refusal_carries_its_code_s_own_words_and_a_field_only_by_name`. |
| R9 | **This report overstated the client's checks** (lines 66 to 68). They reject a wrong owner, mode or peer uid; they do not identify the node. | **Fixed** in "What remains" above. |

`control.md` §1 now says that the group is granted only with the lock held, that an old
socket is removed only when nothing is bound to it, and that the bind goes through `/proc`.
§3 says that `field` is one of the protocol's names.
