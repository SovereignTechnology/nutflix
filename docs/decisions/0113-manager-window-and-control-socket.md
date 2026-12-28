# 113. A manager window for nutflixd over a private control socket

Date: 2026-11-26

## Status

Proposed 2026-11-26. Decided by the maintainer (sovtech). It adds a second runtime beside
ADR 0008 §4's "Tauri 2 + a Rust core", for one tool: the manager. The viewer
(`crates/desktop`) stays on Tauri. Nothing on the wire changes: the control socket is
local to one machine and is not an NFX protocol document. Tracking issue: #135.

## Context

- `nutflixd` is headless. Its settings are command-line flags, its output is status lines on
  stderr, and a running node offers nothing to ask or change: no socket, no admin route,
  no status file. `Daemon` can start, report states and shut down; it cannot add, pause,
  remove or list a video.
- The desktop viewer is for watching. Its window is a web view running JavaScript, and it
  holds its node in the same process as that page.
- The maintainer's direction: a minimal window to manage a node (options, what it seeds,
  downloads, and later a Cashu and Lightning wallet), written in Rust, with security first.
  It attaches to a node that is already running and can start one of its own, which keeps
  seeding after the window closes. A tray icon reopens the window.
- There is no wallet in this repository. The money code is a locked stub until the M2.1
  security stage (`docs/nfx/m2-plan.md`), and #79's questions are open.

## Decision

1. **Two programs, never one.** The window is `nutflix-manager`, a new crate in
   `crates/manager` with its own Cargo workspace, as `crates/desktop` has. It contains no
   node code and links none of `nutflixd`'s dependencies. The node is always the `nutflixd`
   binary built from the main workspace. The lock (`crates/ci/check-locked.sh`) does not
   cover `nutflixd` itself: it pins the money crates and the stubs it names, and checks
   what they are built from against the main workspace's `Cargo.lock`. Keeping the node
   there means the wallet, when it comes, is built only where the lock looks. A manager
   with a node inside it would be money code resolved by a lock file the lock never reads.
2. **egui, not a web view.** The window is drawn by Rust code (egui and eframe, the glow
   renderer). There is no HTML, no JavaScript and no browser engine. The features that
   open links, read system fonts or keep state on disk are off.
3. **One way in: a Unix socket.** `nutflixd run --control <path>` opens a pathname
   `AF_UNIX` socket, mode 0600, in a directory it creates 0700. It refuses a directory
   that is a symlink, belongs to another user, or is open to group or other. It takes a
   lock file first, so a second node cannot take the socket from a running one. It checks
   the peer's uid on every connection. A node that serves another user names that user
   with `--control-allow-uid` and a group of theirs with `--control-group`: the directory
   is then 0710 and the socket 0660, both in that group, and the uid check still decides
   who is answered. Without `--control` there is no socket. There is
   no TCP listener in any mode. A node on another machine is managed by forwarding its
   socket over SSH. The protocol is in [`docs/nfx/control.md`](../nfx/control.md).
4. **No secret comes out of the socket.** No reply carries a node key, a creator key, a
   wallet seed or ecash. One reserved request carries a secret in: `wallet.token.receive`
   takes an ecash token the user pasted into the window, and the node swaps it at a
   trusted mint at once, so the pasted copy is spent; the window held it already.
   A creator key is named by its npub and lives in one directory
   the node owns; no request takes the path of a key. An nsec in any field is refused,
   and the refusal never repeats it.
5. **What the socket may change is short.** Relays (`wss://` only, and never one whose
   connection reaches a private address: §4.5 of the protocol), iroh relays, the
   storage cap and the seeding switch. The store, the state directory and the key files
   are fixed when the node starts. A flag given on the command line is pinned: the socket
   reports it and cannot change it.
6. **Text from the network is hostile.** A title or description from a manifest is shown
   as plain text, capped, with control, bidi-override and zero-width characters removed.
   The window opens no links, plays no video and decodes nothing fetched from the network.
   A peer's IP address is shown only behind a switch that is off each time the view opens
   and is never saved (as the viewer's "Stats for nerds" does).
7. **Removing is careful.** `remove` keeps the files unless asked to delete them, and
   refuses to delete the files of a video this node published: that copy may be the only
   one. The node keeps its own record of what it published, apart from the library, so
   removing a video and adding it again does not lift the refusal. `add` is refused at
   the storage cap; the manager never evicts to make room.
8. **Its own node, in the background.** When no node is running the window offers to
   start one. It starts the `nutflixd` beside its own executable (found through
   `/proc/self/exe`, never `PATH`), in its own process group, and that node keeps seeding
   after the window closes. The window says so the first time, and **Stop node** ends it.
   Nothing is installed to start at login.
9. **The tray icon is a third program.** `nutflix-tray` owns the icon and is the only one of
   the three that talks to D-Bus. Closing the window ends the window's process; the icon
   stays and starts the window again. Its menu shows numbers only, never a title. The window
   starts it, and one runs per login session. It asks the node when it appears and when its
   menu is opened, not in between, and ends once the node has been gone for 30 s. It is a
   build option (`tray`), so that the window's own build has no D-Bus crate in it.
10. **The window sandboxes itself; the tray helper does not.** Before it connects to the
    display, while it is the only thread, the window makes itself not dumpable, sets
    `no_new_privs`, and applies a Landlock ruleset and a seccomp filter. It reads only places the user cannot
    write (libraries and data under `/usr`, named files and directories under `/etc`, the
    graphics card's devices and what `/sys` says of devices, by which the drivers find
    the card, and the window's own `/proc` entry) and, on X11 only, the one X authority
    file. It has no settings file yet, so it writes to no file but those devices. Once
    it has one, it reads that before the ruleset, making it first if it is missing, and
    may then only write that one file in place: the ruleset grants writing and
    truncating on the file itself
    and no right on its directory, so the window can neither open nor remove any other
    file there. A write cut short leaves settings the next window reads as the defaults.
    It executes nothing and makes no network socket, on any kernel: the filter refuses
    `execve`, every `socket` but a Unix one, and `io_uring`, which makes sockets
    without that call. Landlock's rules for TCP (ABI 4) and UDP (ABI 10) are set as
    well and grant nothing; alone they would leave out multipath TCP, and UDP before
    kernel 7.2. Under Wayland it reaches no abstract Unix socket made outside its
    sandbox (`LANDLOCK_SCOPE_ABSTRACT_UNIX_SOCKET`, ABI 6). On X11 that scope is left off:
    libxcb tries the display's abstract name before its file and goes on to the file only
    when nothing listens there, so with the scope no window opens. From kernel 7.1 (ABI 9)
    it reaches only two pathname Unix sockets, by `LANDLOCK_ACCESS_FS_RESOLVE_UNIX`:
    the display's (`$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY`, or `/tmp/.X11-unix/X<n>` on X11),
    granted on the socket file itself, and the control socket it attaches to. That one is
    granted on its directory when this is closed to other users and holds nothing but the
    socket and the node's `control.lock`, so that a node, or an `ssh -L`, that makes its
    socket again there is reached, and how a publish went can still be asked. Where it
    holds anything else, only the socket file there is now is granted. The session
    bus is not among the sockets. The `a11y` build needs it, and the accessibility bus,
    which may be started only later and may listen on an abstract socket. Over the
    session bus every program of the user can be reached or started, so closing the
    others would stop no one there: that build handles neither
    `LANDLOCK_ACCESS_FS_RESOLVE_UNIX` nor the abstract-socket scope, and its window
    says that it can reach other programs' sockets, as one on X11 does. A node whose socket
    is made again beside other files, or in a directory made again, is reached by opening the
    window again. The window shows which of these the kernel gave it, and does not open when
    the kernel has one and refuses it. Wherever the kernel has Landlock, a compromised
    window can neither read nor write a key or the seed itself, wherever `--key` points,
    short of naming the X authority file or the window's settings file, or a hard link to
    one of them, as the key. Before Landlock ABI 3 (kernel 6.2) it can still empty a key its user may
    write, with `truncate(2)`, which Landlock there does not control. Having another
    program of the user read the key is closed only under Wayland, on kernel 7.1 or
    later, in the default build, and with a
    compositor that lets no ordinary client type into other windows. Elsewhere it stays
    open: on X11 any client of the display can send keys to another window (XTEST); before
    7.1, or in the `a11y` build, the window can reach the session bus and have the user's
    service manager start an unsandboxed program. A sandboxed window cannot start a
    program, so when no node is running the window comes up unsandboxed with nothing but
    the offer to start one: it attaches to no node and reads nothing from any network.
    Once a node listens there, the window starts itself again in the same process, and the
    new window finds that node and sandboxes itself before it connects to the display. A
    display over TCP (`ssh -X`) is refused with a message. A node that stops while the
    window is open is started by opening the window again. Landlock carries over
    to every process a sandboxed one starts, and a node or window started under it would
    be crippled, so the tray helper, which starts the window, takes only not-dumpable and
    `no_new_privs`. A ruleset would buy it little: it holds a D-Bus session, through which
    the user's service manager starts any program. The node marks itself not dumpable too.
11. **The wallet is reserved, not built.** When it exists it lives in the node, in the
    locked money crate, and the window sends intents under a `wallet` capability. The
    window may show balances and what was earned and spent, take a deposit, and cash out
    to **one target set on the command line**. Adding or trusting a mint, changing a
    limit, sending a token, paying any other invoice and showing or restoring the seed
    stay on a terminal. The window cannot tell a socket forwarded from another machine
    from a local one, so it counts as local only the node it started itself, whose socket
    lies in its own state directory. On any other socket it ignores the capability, and
    sends no `wallet` request there (`wallet.token.receive` included), until its user
    turns `wallet` on for that socket. This waits for #79 and M2.1; until then the wallet
    tab says it is not in this build.
12. **Where the protocol's types live.** `crates/nutflixd/src/control/proto.rs` holds them and
    depends on serde only. The manager includes that one file by path, and golden vectors
    hold the two sides together. They become a crate of their own at the re-pin M2.1
    needs anyway: a new member of the main workspace is a re-pin.

## What it stops, and what it does not

| Attacker | Stopped | Not stopped |
|---|---|---|
| Hostile titles, relays and peers | Forgery (signatures, sha256), markup and links, a video larger than the cap | A relay that withholds events, or learns the node's IP address and what it asks for |
| Another user of the machine | Everything: the directory, the socket's mode, the uid check | |
| A compromised window | Opening, overwriting or removing a key or the seed file itself, and emptying one from Landlock ABI 3 (kernel 6.2), each only where the kernel has Landlock and unless the key is the X authority file on X11 or the window's settings file, or a hard link to one of them; having another program of the user read a key, under Wayland on kernel 7.1 or later, in the default build, with a compositor that lets no ordinary client type into other windows (decision 10); sending money anywhere but the preset target; changing a mint or a limit; pointing the node's Nostr relays at a `ws://` URL or a private address; deleting what the node published; making a network connection of its own | Every request the window may make: add, pause, remove, publish under a creator key the node holds. An iroh relay name that moves to a private address after it was checked. Having another program read a key everywhere else: through the display on X11, through the session bus before 7.1 or in the `a11y` build. On a kernel without Landlock: opening, overwriting or removing any file its user may. Emptying a key its user may write, with `truncate(2)`, before Landlock ABI 3 (kernel 6.2). |
| A compromised node on another machine | Reaching the window's machine: the client caps frames, cleans every string and ignores `wallet` on any node it did not start | Lying about its own state. Once its user turns `wallet` on for that socket: keeping an ecash token pasted in the window instead of swapping it |
| A program running as the same user | Reading the node's memory | Reading the node's key file (mode 0600, same owner) and using the socket. Out of scope |
| Supply chain | The window holds no secret, but for an ecash token its user pastes, until it hands it to the node; its own lock file and `deny.toml`; the smallest feature set | The egui and winit tree, and zbus in the tray helper, are trusted code |

## Consequences

- **A same-user attacker is not stopped, and this record says so.** The socket's checks keep
  other users out. Marking the node not dumpable matters once a wallet seed is encrypted at
  rest; today the key file is plaintext with mode 0600.
- **Linux first.** The socket, the uid check, Landlock and seccomp are Linux. On a kernel
  before 7.1 Landlock cannot stop a connection to a pathname Unix socket, so the window's
  sandbox there covers files, the network and, under Wayland, abstract sockets, and a
  compromised window can still reach the session bus (decision 10). The window names the
  level it has.
- **Screen readers are off by default.** AccessKit's Linux adapter brings a D-Bus
  connection and about sixty crates, three of them unmaintained. A cargo feature turns it
  on, and that build gives the window the session bus and the accessibility bus, so it
  loses decision 10's last claim. The keyboard works either way.
- **Titles outside Latin, Greek and Cyrillic show as boxes** until the manager ships more
  fonts. It embeds Go Regular and Go Mono (BSD-3-Clause) so that no font licence needs an
  exception in `deny.toml`.
- **The tray needs a host.** A desktop with no StatusNotifierItem host shows no icon; the
  helper exits and the node still keeps seeding.
- **No file is dropped on the window under Wayland** (winit 0.30 has no drop there): a
  package's path is typed or pasted.
- **A CI job for the manager is a re-pin.** `.github/workflows` is pinned by the lock, so a
  job for `crates/manager` waits for the maintainer to read and pin it (#151 carries one).
  Until then `crates/manager/check.sh` is the gate, as `crates/desktop` is checked today.
- **"Bytes sent" is what went out over iroh.** `nfx-node` counts it per video as each
  request for one of its files ends, in memory, and never by peer. What a node's bridge
  or mesh endpoint sent to browsers is not counted yet, and the window says so.
- **`nutflixd` gains flags:** `--control`, `--control-allow-uid`, `--control-group`,
  `--control-allow-shutdown`.
  Its `publish` and `delete` logic moves from the binary into the library, unchanged.
- **Keep-and-seed (decision 0110, NFX-18) is the base.** A video the manager adds is kept
  for the reason `downloaded`, one it publishes for `published`, and neither is evicted to
  make room.
