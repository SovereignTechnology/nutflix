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
| I2 | **`Handler::hello` runs inside the connection's task** (`server.rs:455`), unlike `call`. A panic there closes the connection without a reply. Its slot comes back as the task unwinds. | Info | **Left.** Harmless. Fixed in CodeRabbit round 2 (R19). |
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
| R7 | **`O_NOFOLLOW` checks only the last component** (`private.rs:39`). `link/.` or `link/` opened the directory behind a symlink named `link`, and the checks then passed on it. Not a regression: `KeyDir::open` used the same flags before. | **Fixed.** The parent is opened (`O_PATH`), and the last component is made with `mkdirat` and opened with `openat`, `O_NOFOLLOW` and `O_DIRECTORY`, whatever the path's spelling. A path that does not end in a name (`/`, `..`) is refused. Test: `it_refuses_what_is_open_linked_or_not_a_directory` (`link`, `link/.` and `link/`). |
| R8 | **A refusal's `field` passed by its shape** (`server.rs:579`). Any 1 to 32 of `a-z` and `_` went out, so a handler that put the client's value in `field` (`bunny`) sent it back. | **Fixed.** `field` goes out only when it is in `proto::FIELDS`: the parameters of the methods and the settings. A test holds the list equal to the names the request vectors carry. Tests: `fields_are_the_parameters_and_settings_the_requests_carry`, `a_field_is_sent_only_when_the_protocol_names_it`, `a_refusal_carries_its_code_s_own_words_and_a_field_only_by_name`. |
| R9 | **This report overstated the client's checks** (lines 66 to 68). They reject a wrong owner, mode or peer uid; they do not identify the node. | **Fixed** in "What remains" above. |

`control.md` §1 now says that the group is granted only with the lock held, that an old
socket is removed only when nothing is bound to it, and that the bind goes through `/proc`.
§3 says that `field` is one of the protocol's names.

## CodeRabbit round 2

CodeRabbit reviewed `ed2df6c` (the round 1 fixes): seven inline findings, three more in the
review body, and two architecture notes that restate R13 and R15. Each was checked against
the code; all ten held and are fixed in the working tree. Line numbers are those of
`ed2df6c`.

| # | Finding | Resolution |
|---|---|---|
| R10 | **An address that holds a key reached the log** (`server.rs:698`, Major). `address` wrote any `a` that parses as a video address. A video id is 7 to 63 characters of `a-z`, `0-9` and `-`, so a whole lowercase nsec (63) is a valid one, and a network may begin with `nsec1`. The line was written whatever the outcome, a refusal included. | **Fixed.** `address` now also runs `proto::holds_key`, the test that refuses a `hello`'s client name (one definition, now public), on the network and on the video id. An address that holds a key leaves the line with the method and the outcome only. The creator is 64 hex digits by the protocol, and public, so it is not tested. The check is in `address`, so it covers the address a `publish` result names too. Test: `a_log_line_carries_only_what_is_safe_to_print` (an nsec as the video id and at the start of the network, from the client and from a result). |
| R11 | **A socket path ending in `/` or `/.` was bound by another name** (`server.rs:162`). `Path` splits `/tmp/ctl/sock/` and `/tmp/ctl/sock/.` into `/tmp/ctl` and `sock`; the node bound `sock`, but `Listener::path` kept the spelling given, by which a client looks for a directory and never connects. | **Fixed.** `bind` refuses a path that, as spelled, ends in `/` or `/.`, before it splits it or makes anything. `/tmp/ctl/sock` is unchanged. Test: `it_refuses_a_place_that_is_not_private` (`sock/`, `sock/.`, `sock/./` and `sock/..`, and nothing made). |
| R12 | **The lock file could be left unwritable** (`server.rs:193`). It is made with mode 0600 less the umask. Under a umask of 0200 it was 0400: the start that made it held a writable descriptor, and the next start failed to open it (`EACCES`). | **Fixed.** Once the lock is held, a lock file whose mode is not 0600 is set to 0600 on its descriptor. The open flags are unchanged, and a start refused by the lock changes nothing. Test: `a_lock_made_under_umask_0200_opens_again`. The umask is the whole process's, and the tests beside it make files and check their modes, so the test runs itself again as a child process that runs it alone, and changes the umask there. |
| R13 | **A grouped start opened the directory before it checked the socket's name** (`server.rs:206`, and an architecture note). With a group, `grant` made the directory 0710 in that group, then a non-socket at the name refused the start. The directory stayed 0710, and a start without the group then refused it as open to group. | **Fixed.** With the lock held, the name is checked first (its type and owner, the probe for a listener, and the removal of a dead socket), and only then is the directory granted. The mode and group it had are read before the grant; if the bind, the check after it, or the socket's chmod or chown fails, they are put back on the directory held, the mode first so that no group is let in to more than it had. `Private::grant` also puts the group back if it moved the directory and then failed to set the mode. Tests: `a_grouped_start_refused_at_the_socket_s_name_leaves_the_directory_as_it_was`, `a_directory_given_to_the_group_is_put_back_as_it_was`. The second runs the putting back alone: none of the steps after the grant can be made to fail in a test. |
| R14 | **A frame read past its deadline was taken** (`server.rs:524`). `timeout_at` polls the read before its timer, so a read that finds its bytes at its first poll returns `Ok` even after the deadline. | **Fixed.** The header's and the body's reads go through `read_by`, which reads the clock again after a read that succeeded and refuses one that ended past the deadline. Test: `a_read_that_ends_past_its_deadline_is_not_taken`. It shows the bytes were read, so the clock refused the read, not the timeout. |
| R15 | **`KeyDir::open(".")` stopped working** (`private.rs:46`, and an architecture note on the `KeyDir` contract). R7 names the directory by its last component in its parent, and `.` has none, so it was refused before any check. Before R7 a private working directory was taken. | **Fixed.** `.` alone is the working directory: opened as it is, with no name looked up and nothing made, and checked like any other (owner and mode). `link/.`, `link/`, `..` and `/` are still refused. The socket's own path rule (R11) is in `Listener::bind`, apart from the key directory's. Tests: `dot_is_the_working_directory_checked_like_any_other`, which reads `.` from a directory descriptor (`private::open_at`) rather than change the test process's working directory under the tests beside it; `it_refuses_what_is_open_linked_or_not_a_directory`, unchanged. |
| R16 | **`control.md` gave one length limit** (lines 33 to 35). The node also checks `/proc/self/fd/<fd>/<name>`, which is the longer of the two when the directory's own path is shorter than `/proc/self/fd/<fd>`. | **Fixed** in §1: both must fit, and the second may need a shorter file name. |
| R17 | **A pipe split the R7 row** (line 146). `O_NOFOLLOW \| O_DIRECTORY` started a fourth cell. | **Fixed:** "`O_NOFOLLOW` and `O_DIRECTORY`". |
| R18 | **`vectors.json` held a key-shaped literal** (line 2612): 64 hex digits, for the `client` refusal. | **Fixed.** The vector is gone; the same request is made at run time, parsed and refused (`invalid`, field `client`). The `nsec1` prefix vector stays: it is not key-shaped. Tests: `a_client_name_that_holds_a_key_is_refused`, `every_refused_vector_is_refused_with_its_code`. |
| R19 | **A `hello` that panics closed the connection without a reply** (`server.rs:559`). I2 above, left in the first review. | **Fixed.** `hello` runs as a task of its own, as a call does. If it fails, the client is told `internal` and is not greeted. Test: `a_hello_that_fails_is_answered_internal_and_greets_nobody`. |

`control.md` §1 now says that the lock file is 0600 whatever the umask, that the socket's
name is checked before the group is given the directory and that a start that fails after
that puts the directory back, that a path ending in `/` or `/.` is refused, and that both
socket paths must fit `sun_path`. §4 says that an address that holds a key is not logged,
and §4.1 that a `hello` the node fails to answer greets nobody.

## CodeRabbit round 3

CodeRabbit reviewed `199ee17` (the round 2 fixes, merged with main): six inline findings,
two more in the review body, and two architecture notes, one of which restates R22. Each was
checked against the code; all held and are fixed in the working tree, one of them (R27)
narrowed rather than closed, as the finding itself says it can only be. Line numbers are
those of `199ee17`.

| # | Finding | Resolution |
|---|---|---|
| R20 | **A grouped start killed part way left the directory open** (architecture). The directory was given to the group before the bind, and put back only by a start that saw its own failure. A node killed between the two left it 0710 in the group, with no listener and no record to put it back by. | **Fixed: the grant is the last step.** With the lock held, the node checks the socket's name, binds, checks the socket after the bind, sets its mode and group, and only then gives the directory to the group. A start that fails, or is killed, before that leaves the directory as it was; one killed after it had a listener in its final state. A failure of the grant itself removes the socket (`Drop`, with the lock still held). `put_back` is gone: nothing after the grant can fail. `Private::grant` still puts the group back when it moved the directory and then could not set the mode. Test: `a_grouped_start_whose_bind_fails_leaves_the_directory_as_it_was` (a directory of mode 0500, where the bind fails: on `199ee17` the grant made it 0710 first and the bind went through). Root writes to any directory, so as root the test runs itself again as another user (uid and gid 4242, no other groups), in a directory root makes for that user; it is skipped, and says so, where that user cannot run the test binary. |
| R21 | **A group the node could not set back** (`server.rs:410`, `private.rs:141`). An owned 0700 directory may be in a group its owner is not in (a setgid parent made it so). The owner may move it into a group they are in, but not back, and the failed `fchown` back was discarded. | **Fixed.** With a group named, the check (at open, and again at the grant) refuses a directory in a group the node's user could not give it again: not the named group, not its effective group, not one of its groups (`getgroups`). Root may give any. It also refuses a named group the user is not in, with the same message `chown` gave, now before anything is made rather than part way. If putting the group back fails all the same, the error says so (`could not be made 0710 …, and was left in group …`). Test: `a_directory_its_user_could_not_put_back_in_its_group_is_refused`. Only root can make such a directory: as root it makes one, then runs the rest as uid 4242 with no other groups (first showing that the owner can move a directory out of that group and cannot move it back). As anyone else it is skipped. |
| R22 | **An ACL let more than the group through** (`private.rs:137`, and an architecture note). In a 0700 directory with a named ACL entry, the mask (the group bits) lets that entry in to nothing. Mode 0710 opens the mask, and the entry with it, whatever group the user is in. | **Fixed.** With a group named, the check reads the held directory's `system.posix_acl_access` (`fgetxattr`) and refuses one that holds anything but the owner, group and others entries: a named user or group, or a mask. None there (`ENODATA`), or no ACLs on the filesystem (`ENOTSUP`): accepted. An ACL that does not parse, or is too long for the buffer, counts as extended. A directory without a group is not read: at 0700 the mask lets no entry in. Tests: `an_acl_is_extended_by_anything_its_mode_does_not_show` (the format, from bytes made in the test), `a_directory_with_an_acl_beyond_its_mode_is_not_given_to_a_group` (a named user's entry set with `fsetxattr`, as `setfacl` sets one, then removed; skipped on a filesystem without ACLs). The socket file may inherit a default ACL; its named entries cannot pass through the directory, so it is not read. |
| R23 | **An nsec was refused only in `hello.client`** (`server.rs:606`). ADR 0113: an nsec in any field is refused, and the refusal never repeats it. A `publish.title` holding one reached the handler. | **Fixed** in `Call::check`, which both ends run. After the length checks, every string anywhere in the parameters (in a list, or inside `settings`) is searched for `nsec1` in any case. One found is `invalid`, with `field` the parameter it is in (`settings` for a setting) and the code's fixed text. The 64 hex digits stay refused in `client` only: hex names a creator and an attempt elsewhere. An npub cannot hold `nsec1` (its bech32 part has no `1`); no vector changed. Tests: `an_nsec_in_any_field_is_refused_by_its_field_and_never_repeated` (every string parameter, built at run time), `every_refused_vector_is_refused_with_its_code` (two new vectors: a title and a relay holding the prefix, neither shaped as a key), `a_frame_that_is_not_a_request_is_refused_and_the_next_is_served` (over the socket, never reaching the handler). |
| R24 | **A refusal replayed by `publish.status` went out as the handler wrote it** (`server.rs:685`). A `publish` refusal sent directly had its `field` kept only by name (R8); the same refusal inside a `publish.status` result was sent whole, a path in `field` among it. | **Fixed.** `reply_to` takes the method. A `publish.status` result with an `error` is read as a status and rebuilt by the same rule as a direct refusal (`refusal`): its code (`internal` for one only the server gives or none a node sends), `field` only from `proto::FIELDS`, nothing else. One that is not a status in one of its three forms is `internal`. Running and successful statuses go out as they are. Test: `a_replayed_publish_refusal_says_no_more_than_the_refusal_did`. |
| R25 | **A change's log line wrote the creator** (`server.rs:771`). The creator in an address is checked only to be 64 lowercase hex digits, which a secret key in hex also is, and the line was written whatever the outcome. | **Fixed.** A change's line names a video by its namespace and video id (`nfx:testnet:1:big-buck-bunny`), built from the parsed address, for an address from the client and one a handler's result names alike. Round 2's test of the network and the video id (`holds_key`) still applies. Tests: `a_log_line_carries_only_what_is_safe_to_print` (a hex secret as the creator, from a request and from a result), `a_change_is_logged_as_the_client_is_told_it`. |
| R26 | **`control.md` promised too much of a retry without the group** (line 30). A start refused with a group leaves the directory as it was, which is fit for a start without one only if it was before: a 0710 directory from an earlier grouped run is refused. | **Fixed** in §1, with R20's order and R21's and R22's refusals. |
| R27 | **A stop could come between the stop's poll and the dispatch** (`server.rs:539`, review body). The biased `select!` polls the stop first; a stop set while `next_frame` completed in the same poll was not seen, and that frame was dispatched. | **Narrowed.** After `next_frame` returns a frame, the stop is looked at once more, and the connection is closed without dispatching if it is set. A stop set after that look still comes after the request, which is then finished; the comment now says that a stop is ordered at the poll, not at its send. No test: the window is between two instructions of one poll. |
| R28 | **The first byte's read had no deadline check after it** (`server.rs:562`, review body, unverified). It used `timeout`, which polls the read before its timer, unlike the header and the body (R14). | **Fixed.** The first byte goes through `read_by` with an absolute idle deadline, as the rest of the frame does. Covered by R14's `a_read_that_ends_past_its_deadline_is_not_taken`, which tests `read_by` itself. |

`control.md` §1 now says that the directory is given to the group last, that the node's
user must be in the group, that a directory in a group it could not set back or with an
extended access ACL is refused with `--control-group`, and when a start without the group
works after one refused with it. §3 says that an nsec in any field is refused, and that a
replayed `publish` refusal follows the rules of a direct one; §4 that a video is logged by
its namespace and id, without its creator; §4.1 that the 64 hex digits are refused in
`client` only; §4.9 that a replayed refusal is the code and a `field` by name.
