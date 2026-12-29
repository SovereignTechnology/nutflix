# nutflix-manager

A small window onto a `nutflixd`: what it holds, what it downloads and seeds, what a creator
has published, publishing a package of your own, and the node's options.
It talks to the node over the node's private control socket (`docs/nfx/control.md`,
ADR 0113) and nothing else.

## What it is, and is not

- **Two programs.** The window holds no keys, opens no network socket and links no node
  code: the node is always `nutflixd`. The protocol's types are the node's own file
  (`crates/nutflixd/src/control/proto.rs`), included by path, so both sides decode the same
  golden vectors (`crates/nutflixd/src/control/vectors.json`).
- **Pure Rust.** egui/eframe over OpenGL (glow); no web view, no JavaScript, no wgpu.
  The window draws its own title bar, so winit never shells out to `dbus-send`.
- **Everything a node sends is untrusted text.** Titles, details and settings are cleaned
  when they arrive (`src/text.rs`): control, bidi-override and invisible characters are
  dropped and every string is capped. Nothing is a link, nothing is played or decoded.
- **The fonts are compiled in** (Go Regular and Go Mono, BSD-3-Clause, `fonts/LICENSE`).
  They cover Latin, Greek and Cyrillic; other scripts in a title show as boxes for now.
- **It hardens itself first**: non-dumpable (no ptrace or `/proc/<pid>/mem` from other
  processes of the same user) and `no_new_privs`. Then it goes into a sandbox (below). The
  Overview says which of these took effect.

## Which node

```
nutflix-manager                the own node if running, else the service node, else offer to start one
nutflix-manager --socket PATH  the node whose control socket is PATH
nutflix-manager --demo         a node in memory, to look at the window
```

- **Your own node** is the `nutflixd` in the same directory as `nutflix-manager` (never one on
  `PATH`; it must be root's or yours and closed to writes by others). It keeps its key,
  state, log and socket in `$XDG_STATE_HOME/nutflix-manager` (mode 0700), runs in its own
  process group with a fixed environment, and **keeps seeding after the window closes**.
  The next start attaches to it; **Stop node** on the Overview stops it. With
  `LD_PRELOAD`, `LD_AUDIT`, `LD_LIBRARY_PATH` or a proxy variable set, the window will not
  start it (the fixed environment would silently drop torsocks and the like): start
  `nutflixd` under that wrapper and attach with `--socket`.
- **The service node**'s socket is `$XDG_RUNTIME_DIR/nutflixd/control.sock`.
- **A remote node** (on `server`, say): forward its socket into a directory only you can
  open, then attach:
  ```
  install -d -m 0700 ~/.local/state/nutflix-remote
  ssh -N -L ~/.local/state/nutflix-remote/server.sock:/run/user/1000/nutflixd/control.sock server &
  nutflix-manager --socket ~/.local/state/nutflix-remote/server.sock
  ```
  The window refuses a socket whose directory is open to group or others, or not yours.

A node started elsewhere has what its command line gave it, which the window cannot change:

- **Seeding off** stops the node's library, and until it is on again the node adds, resumes
  and publishes nothing. Videos named on its command line are seeded (`--seed`, `--fetch`) or
  served (`--pull`) either way. The node does not tell the window whether there are any, so
  the window says it of every node it did not start.
- A node started **without `--key`** offers its options alone: no library, no publishing.

## Finding a creator's videos

The Library's **Add** field takes a video's address or a creator's npub. An npub is looked up
on one network (the one most of the node's videos were on when the window connected, unless
you type another): tick the videos you want, and the node is asked for them one at a time,
since it looks for a seeder of each for up to a minute. The node's relays see which creator
you ask about.

The rest wait in the window and are asked for only while it is open. They wait longer while
the node is not connected, is stopping, has seeding off or can reach none of its relays. When
another node answers at the socket, they are dropped.

A key in hex is not taken, because a secret key looks the same. Nothing that holds an `nsec`
is sent, from any field of the window. Once the button beside it is pressed, the field with
the key is emptied (in Options it shows what the node has again), and undo does not bring the
key back.

## Publishing

**Publish** puts a package on the node's relays under one of the node's creator keys:

- The package is a folder `nutflix-package` made, **on the node's machine**, that belongs to
  the node's user and that nobody else can write to. The window sends its path, never a file.
- The keys are the node's: files in `creator-keys` in its state directory. The window can ask
  it to make one, and never sees, exports or deletes one. Back that folder up.
- What goes out is public for good, so the window shows it once more and asks. It points out
  64 hex digits in the title, description or tags: they may be a file's hash, or a secret key.
- The node copies and checks the whole package before it publishes, which can take minutes.
  The window goes on meanwhile, over a second connection, and asks the node how it went.
- **Close the window only once it says that you can.** Until then the request may still wait
  in it, behind a video being added. After that the node goes on without the window.
- A node takes 4 connections at once, and a publish the window left to it holds one until it
  is done.
- Should another node answer at the socket meanwhile, the window says so, and asks the one it
  sent the publish to how it went once that one answers again. That holds for every change you
  ask for, and for looking up a creator: each goes to the node the window showed then, or to
  none.
- A node started without `--key` does not say which node it is. So the window takes it for
  another one each time it connects: open questions close, unsaved options are dropped, and a
  change not sent by then is not sent.
- Withdrawing a video is not in the window: `nutflixd delete` on a terminal.

## The tray icon

`nutflix-tray` is a program of its own, and the only one here that speaks D-Bus. Put it in the
same directory as `nutflix-manager` and the window starts it, for the own node and for the
service node. Closing the window ends the window; the icon stays:

- a click, or **Open** in its menu, opens the window again;
- its menu says how many videos are downloading and seeding, never which, and whose node that
  is: your own while it runs, else the service node (an open window stays with the one it was
  opened for);
- **Stop node** takes a second click, and is there only for a node that allows it (your own
  does). It says so when the node did not confirm the last try.

It asks the node when it appears and when its menu is opened, and not in between. It ends when
the node has been gone for 30 s, and at once on a desktop that shows no tray icons: GNOME does
not without its AppIndicator extension. The node goes on either way.

## The sandbox

Before it connects to the node or to the display, the window gives up what it does not need, by
Landlock and by a filter on its system calls (`src/sandbox.rs`). It cannot get it back:

| It cannot | From kernel |
|---|---|
| read any file but the system's (`/usr`, a few places in `/etc`, what `/sys` says of the devices), its own entry in `/proc` and, on X11, `~/.Xauthority` or the file `XAUTHORITY` names | 5.13 |
| write, make, move or delete a file | 5.13 |
| start a program, or make a network socket of any kind | any |
| empty a file | 6.2 |
| signal another program or, on Wayland, reach a socket by an abstract name | 6.12 |
| reach a socket by its file, but for the node's and the display's | 7.1 |

The Overview says what the kernel here leaves open. What follows from it:

- **A window that offers to start your node shows no node.** It is outside the sandbox, since it
  starts a program, and it reads nothing from any node or network. Once your node is up the
  window closes and opens again, inside.
- **A window that shows a node starts none.** If yours stops, close the window and open it again.
- **Give the node's socket a directory of its own**, for `ssh -L` too, and make it before you open
  the window. From kernel 7.1 the window reaches a socket made after it opened, by a node that
  starts late or again, only when it found nothing else in that directory (the node's
  `control.lock` aside) and the directory is still the same one. Otherwise close the window and
  open it again. The new one cannot ask how a publish of the old one went, and does not have the
  videos the old one still had to ask for.
- **No window opens when the sandbox fails**: when the kernel has a part of it and refuses it to
  the window. A part the kernel does not have is only missing, and the Overview says so.
- **It holds less on X11.** Every program on an X11 display can type into the others' windows, a
  terminal's too, and no sandbox changes that. Sockets with an abstract name stay open there as
  well: the library that connects to the display gives up when it is refused one. The Overview
  says so.
- **It opens no display over the network**, such as `ssh -X` gives. Run the window where the
  display is, and forward the node's socket.
- Your own mouse pointers, key compositions (`~/.XCompose`) and drawing settings (`~/.drirc`)
  are not read. The graphics driver keeps no cache on disk.
- The `a11y` build can reach every socket, since a screen reader needs the session bus. Over
  that any program of yours can be started, so there the sandbox stops a mistake more than an
  attacker.
- The tray icon's program is not in a sandbox: it starts the window.

## Build and check

Its own Cargo workspace and lock, apart from `crates/`:

```
cargo build --release --manifest-path crates/manager/Cargo.toml                  # the window
cargo build --release --manifest-path crates/manager/Cargo.toml --features tray  # and the icon
crates/manager/check.sh          # fmt, clippy, tests, cargo-deny, with each feature; in Kata
crates/manager/e2e.sh            # the window over real nodes, headless: publish, look up,
                                 # download, remove; needs ffmpeg, in Kata too
crates/manager/window.sh         # the program itself on X11 and Wayland, in its sandbox;
                                 # needs xvfb, weston, strace, imagemagick, in Kata too
```

`--features a11y` builds in screen-reader support (AccessKit). It is off by default: it
adds about 60 crates and a D-Bus connection (zbus), whose split-off crates carry
"unmaintained" notices (`deny.toml`). This zbus also has a known fault (RUSTSEC-2026-0724):
another program of the same login session can cut the window off from the screen reader until
the window is started again. AccessKit has no release with the fixed zbus yet.

`--features tray` builds `nutflix-tray` as well, with zbus, the same notices and the same fault:
an icon that is cut off ends, and the next window starts it again. The window itself is the same
with it.

## Not yet

Bytes sent per video, and the wallet (after M2.1).
