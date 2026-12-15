# nutflix-manager

A small window onto a `nutflixd`: what it holds, what it downloads and seeds, and its options.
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
  processes of the same user) and `no_new_privs`. A Landlock sandbox comes later; the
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

## Build and check

Its own Cargo workspace and lock, apart from `crates/`:

```
cargo build --release --manifest-path crates/manager/Cargo.toml
crates/manager/check.sh          # fmt, clippy (also with a11y), tests, cargo-deny; in Kata
```

`--features a11y` builds in screen-reader support (AccessKit). It is off by default: it
adds about 60 crates and a D-Bus connection (zbus), whose split-off crates carry
"unmaintained" notices (`deny.toml`).

## Not yet

Looking up a creator and publishing (the next change), the tray icon (`nutflix-tray`), the
Landlock sandbox, bytes sent per video, and the wallet (after M2.1).
