# NFX desktop viewer

A Tauri 2 window around `nutflixd`'s node. Give it one or more scoped relays and a video
address (`38504:<creator>:<namespace>:<video-id>`). It then:
1. resolves the signed manifest (NFX-02) and learns seeders from verified beacons
   (NFX-03);
2. plays over `nfx://` while the video is fetched over iroh. Every file is checked
   against its sha256 before it plays (NFX-05 §4);
3. keeps and seeds what its user watches (NFX-18, decision record 0110), unless "Seed
   videos I watch" (the `share` setting) is off. It is on by default, existing installs
   included, and the page says once what that makes public before anything is kept:
   - a video played for a minute (seeks not counted) is fetched whole in the background,
     in the renditions that played, and seeded while the app runs, and again after a
     restart (`kept.json`). It stays the revision that played: a new one by its creator is
     neither fetched nor seeded in its place until it too plays for a minute. One left
     before the minute keeps nothing: the files the app fetched for it are deleted when the
     next play starts, or at the next start;
   - seeding announces each kept video publicly, signed with this node's key, with this
     computer's public address. No address that is not public is announced
     (`public_addrs_only`), and the router is never asked to open a port, sharing or not.
     It fetches under an iroh identity of its own, a fresh key at every start that serves
     nothing: a fetch never uses the id its beacons name, so a seeder it watches from is not
     shown that id. That does not make the two unlinkable: both share this computer's public
     address and the network's iroh relays, which can tie them together (NFX-18 §4);
   - kept videos share a disk cap (`cap_gib`, 20 GiB by default): the least recently
     watched are deleted first to make room, never the one playing; at most 100 are kept,
     and at most 20 videos or 16 GiB start to be kept in any hour (NFX-18 §2.4). Past that,
     a video played for a minute is kept as far as it played, neither fetched further nor
     seeded, until a later minute of play finishes it;
   - turning sharing off stops all announcing at once. Kept files stay, and play. A
     settings change that turns sharing off stays off even when the new settings cannot
     start and the old ones come back;
4. keeps a history of what was watched (when, where playback was, at most 500 videos) on
   this computer only, with each video's kept and seeding state; a kept video the history
   no longer lists is shown after it. "Remove" takes a video off the kept list (saved
   first), has the node let go of each revision of it, deletes this computer's copy (but
   files another kept video uses) and then takes it off the history. Files the app did not
   fetch itself, or that this node published, stay, and the page says so. When a step fails
   the page says so and the video stays in the history: removing it again finishes;
5. orders the seeders it pulls from by seeder ratings (NFX-16) only if they are set up:
   the user's npub and at least one general relay. The node then reads the user's follow
   and mute lists and the ratings of those they follow, and tries well-rated seeders
   first. Ratings never block a seeder, and the app publishes none. Reading one's own
   lists tells those relays that this computer's address goes with that key, so this is
   off by default too;
6. shows where the bytes came from in "Stats for nerds" (right-click the video, the button
   under it, or `n`; nfx #99): each iroh seeder by a short id with the bytes and blobs it
   sent, and the player's own numbers (resolution, buffer, dropped frames). Seeders'
   addresses and whether a path is direct or through a relay appear only behind its "Show
   addresses" switch, which is off each time the panel opens.

```sh
./run.sh      # build (release) and start; needs web/player's npm ci for hls.js
./e2e.sh      # end to end in a private headless GNOME Shell: prints RESULT PASS|FAIL
NFX_E2E_DISPLAY=xvfb ./e2e.sh   # the same on a private Xvfb, where GNOME Shell can't run
```

GNOME Shell needs systemd-logind, so in a container or a Kata guest the e2e runs with
`NFX_E2E_DISPLAY=xvfb` (needs `xvfb`).

It is a separate Cargo workspace, so Tauri's and WebKitGTK's tree stays out of the main
CI. Check it locally:
- `cargo clippy -- -D warnings`
- `cargo deny --manifest-path Cargo.toml --config deny.toml check`

## Linux runtime

Needs WebKitGTK plus these GStreamer plugins (spike S2):
- `gstreamer1.0-plugins-base`;
- `gstreamer1.0-plugins-good` (`qtdemux`, `aacparse`);
- `gstreamer1.0-plugins-bad` (`h264parse`, and `openh264dec` as a fallback decoder);
- `gstreamer1.0-libav` (`avdec_h264`, `avdec_aac`).

## Data

The data directory is the app's data dir, or `NUTFLIX_VIEWER_DATA`:

| Path | What |
|---|---|
| `node.key` | This node's Nostr key, mode 0600, created on first run. Never printed; only the public key is shown. |
| `settings.json` | `version` (1; a file without it is from before keeping, and sharing turns on when it is read), `relays` (Nostr scoped relays), `iroh_relays` (the network's own iroh relays; none disables relaying, so direct connections only), `share` (keep and seed what is watched; `true` unless turned off), `keep_notice_seen` (the user answered the notice; nothing is kept before), `cap_gib` (disk space for kept videos), and for seeder ratings `rating_root` (the user's key, hex; unset = off), `rating_trusted` (more keys, hex) and `general_relays`. Written whole and atomically. |
| `kept.json` | The kept videos: `a`, `root` (the revision kept), `title`, `size` (bytes, once whole), `kept_at`, `last_watched`, `renditions` (those that played; absent: every one) and `partial` (kept as far as it played; absent: false). An entry that is not `partial` is seeded again at start while sharing is on, bound to that revision and those renditions: from the store when whole, its missing files fetched first otherwise (a keep the app closed during finishes then), a file that does not match its sha256 fetched again. A `partial` entry stays on this computer as it is: at start it is neither fetched further nor seeded. A file that cannot be read is never taken for an empty one: nothing is kept, let go or deleted (no start-up sweep, and no seeded video's tags dropped, either) until it can be read, and it is never written over meanwhile. |
| `history.json` | What was watched: `a`, `title`, `position` (seconds), `watched_at`. Never published. |
| `fetched.txt` | The files in `store/` that the app put there itself, a line each: the sha256 and the file's modification time. They are the only files the app ever deletes, but for one that no longer matches its sha256, which it drops to fetch it again. Without this file, or while it cannot be read, everything in the store stays. |
| `store/` | Content by sha256: the kept videos, the one playing, and whatever another program put there. At start the app deletes what it fetched itself for videos that are not kept, and nothing else ("Clearing old files" below). `store/.nutflixd/` holds iroh-blobs' index. A data directory made before the rename has `store/.nfxd/` instead: it is kept and used as long as there is no `store/.nutflixd/` (with both, `.nutflixd` is used). |

`NFX_DESKTOP_DATA`, the variable's name while nutflix-viewer was nfx-desktop, is read when
`NUTFLIX_VIEWER_DATA` is not set, so a setup made before the rename keeps its key and settings.

### Clearing old files

A `nutflixd` may seed videos from this store that only its command line names, so the app
deletes a file only when `fetched.txt` says that the app put it there, as the file is now. It
looks at the video as a whole first: when another program put its hash list there, no file of
it goes. Everything else stays, and takes space, until you delete it yourself:
- what the app fetched before it kept `fetched.txt` (0.1.5's viewer deleted nothing, so every
  video ever played in it is still there);
- a video a `nutflixd` fetched, also after you remove it from the History;
- what the app fetched while it could not write `fetched.txt`, or before that file was lost, or
  before the store was copied with a tool that does not keep modification times exactly;
- `.tmp-…` files that a program left when it was stopped in the middle of a write.

**Known limit:** the app cannot know that a `nutflixd` came to use a video after the app fetched
it. When you name a video on a `nutflixd` command line that this app put in the store, the app
still deletes it when its play ends, when it makes room or when you remove it, and the node has
to fetch it again. Give such a node a store of its own.

To clear the store by hand, close the app first. Do it only if no `nutflixd` uses this store:
nothing here says which files such a node needs. (Give it a store of its own first.)
- **Everything at once:** delete the `store/` directory, unless there is a `published.json`
  beside it: this computer's copy of a published video may be the only one. Kept videos are
  fetched again at the next start, from whoever seeds them then; one kept in part, when you
  play it.
- **Only what nothing uses:** this lists those files in `unused.txt` and deletes nothing (it
  needs `jq`). It keeps every file of a kept or published video off the list, and fails, with
  no list, when it cannot tell which those are.

  ```sh
  cd "<data directory>"
  bash -euo pipefail >unused.new <<'END' && mv unused.new unused.txt
  roots=$([ ! -e kept.json ] || jq -r '.[].root' kept.json)
  named=$roots
  if [ -e published.json ]; then
    named+=$'\n'$(jq -r '.videos[][]' published.json)
    roots+=$'\n'$(jq -r '.files_unknown // [] | .[]' published.json)
  fi
  for root in $roots; do
    named+=$'\n'$(jq -r '.files[].sha256' "store/$root")$'\n'$root
  done
  ls -A store | grep -E '^([0-9a-f]{64}|\.tmp-.*)$' |
    grep -vxF -f <(printf '%s\n' "$named") || [ $? -eq 1 ]
  END
  ```

  Then, if you agree with the list, `(cd store && xargs -r rm -- <../unused.txt)` deletes
  those files.

## Security

- **The page trusts nothing it fetches directly.** Bytes come only from `nfx://`, which
  the node's origin serves after re-hashing them. It serves only files of hash lists
  verified against a signed manifest (NFX-05 §6.2).
- **The CSP allows only the app's own scripts**, with no inline script. Media and fetch
  go to `nfx:` / `http://nfx.localhost`. The page builds the DOM with `textContent`
  only.
- **Rating keys are npubs only.** Bare hex would let a pasted secret key pass for a public
  key and go out to relays as a filter. An nsec is refused as one, and no refusal repeats
  the key it was given.
- **Relays must be `ws://` or `wss://`.** Addresses and deletions are handled with
  `nfx-proto`'s parser, never a generic Nostr one (NFX-02 §2).
- **Watching and seeding use different iroh identities** (NFX-18 §4). The node runs two
  iroh endpoints over one blobs store: one serves and is the only one named in tickets and
  beacons; the other only dials, has a fresh key at every start and refuses every incoming
  connection. Every fetch, a watch's on-demand pulls included, goes out from the second, so
  a fetch never uses the id this computer's beacons name, and a seeder is not handed the
  two ids as one. That is not unlinkability: both share this computer's public IP address
  and the network's iroh relays, which see both ids, so a seeder or a relay that compares
  addresses can still tie the watch to what this computer seeds.
