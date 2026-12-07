#!/usr/bin/env bash
# The desktop viewer end to end, in a private headless GNOME Shell (nothing appears on
# the user's screen):
#   ffmpeg clip → nutflix-package → nutflixd seeder with an embedded scoped relay; the app in test
#   mode watches the address before the manifest exists, the manifest is published, the app
#   learns the seeder from a verified beacon, plays over nfx:// with bytes fetched over iroh
#   and verified, keeps it once enough has played (2 s here, a minute for a user: the clip
#   is 12 s long) and ends up seeding the video itself, kept in its kept.json and history.
#   With sharing off it plays, keeps nothing and only serves. The first run also has seeder
#   ratings (NFX-16) on, read from the embedded relay, which holds none: playback must not
#   change.
# NFX_E2E_DISPLAY=xvfb runs the app on a private Xvfb (X11) instead, where GNOME Shell
# cannot run: it needs systemd-logind, which a container or a Kata guest lacks.
# Every process started here runs in its own session and only those are killed. The work
# dir (throwaway keys included) is removed on exit. Prints RESULT PASS|FAIL.
set -euo pipefail
case ${NFX_E2E_DISPLAY:=gnome-shell} in
  gnome-shell|xvfb) ;;
  *) echo "NFX_E2E_DISPLAY must be gnome-shell or xvfb" >&2; exit 2 ;;
esac
here=$(cd "$(dirname "$0")" && pwd)
crates=$(cd "$here/.." && pwd)
work=$(mktemp -d "${TMPDIR:-/tmp}/nutflix-viewer-e2e-XXXXXX")
# A display name of this run's own: a fixed one would find the socket a killed compositor
# left behind, and the app would dial a dead display.
display="nutflix-viewer-e2e-${work##*-}"
runtime=${XDG_RUNTIME_DIR:-/run/user/$(id -u)}
chmod 700 "$work"
pids=()
cleanup() {
  for p in "${pids[@]}"; do kill -TERM -- "-$p" 2>/dev/null || true; done
  rm -rf "$work"
  rm -f "$runtime/$display"-* "$runtime/$display"-*.lock
}
trap cleanup EXIT

wait_for() { # file pattern seconds
  for _ in $(seq 1 $(( $3 * 5 ))); do grep -qE "$2" "$1" 2>/dev/null && return 0; sleep 0.2; done
  echo "timed out waiting for /$2/ in $1:" >&2; cat "$1" >&2 || true; return 1
}

cargo build --release --locked --manifest-path "$crates/Cargo.toml" -p nutflixd -p nfx-media --bins -j 4
bin=$crates/target/release
cp "$crates/../web/player/node_modules/hls.js/dist/hls.min.js" "$here/ui/hls.min.js"
# The page runs this script with IPC access: only the pinned hls.js 1.7.4 build is used.
hls_sha256=cfc70cc9e9fc63d071919e087670abc760c8fd1bc889b88588026e4d22193bbe
echo "$hls_sha256  $here/ui/hls.min.js" | sha256sum -c --quiet - \
  || { echo "hls.min.js is not the pinned hls.js 1.7.4 build" >&2; rm -f "$here/ui/hls.min.js"; exit 1; }
(cd "$here" && nice -n 10 cargo build --release --locked -j 4)

ffmpeg -hide_banner -loglevel error -f lavfi -i testsrc2=size=1280x720:rate=30 \
  -f lavfi -i sine=frequency=440:sample_rate=48000 -t 12 -c:v libx264 -preset ultrafast \
  -pix_fmt yuv420p -c:a aac "$work/clip.mp4"
"$bin/nutflix-package" "$work/clip.mp4" --video nfx:testnet:1:desktop-e2e-clip --out "$work/pkg" \
  --max-height 720 --preset veryfast > /dev/null
creator=$("$bin/nutflixd" key new "$work/creator.key")
pub=$(sed -n 1p <<< "$creator")
npub=$(sed -n 2p <<< "$creator")
a="38504:$pub:nfx:testnet:1:desktop-e2e-clip"

# The seeder, with the scoped relay the app will use.
setsid "$bin/nutflixd" run --key "$work/creator.key" --store "$work/pkg/store" --seed "$a" \
  --embed-relay 127.0.0.1:0 2> "$work/seeder.log" &
pids+=($!)
wait_for "$work/seeder.log" 'embedded relay: ws://' 30
relay=$(grep -oE 'ws://[0-9.:]+' "$work/seeder.log" | head -1)

# The app, in its own headless display server, with its own data dir: once with sharing off
# (it plays and only serves), once with sharing on (the default: it plays, keeps and seeds).
start_app() { # share tag [more JSON fields]
  local json
  json=$(printf '{"a":"%s","relays":["%s"],"share":%s%s}' "$a" "$relay" "$1" "${3:-}")
  setsid dbus-run-session -- bash -c '
    if [ "$5" = xvfb ]; then
      # Xvfb picks a free display itself and writes its number to fd 3.
      Xvfb -displayfd 3 -screen 0 1280x720x24 -nolisten tcp 3> "$6" >/dev/null 2>&1 &
      for _ in $(seq 1 100); do [ -s "$6" ] && break; sleep 0.2; done
      [ -s "$6" ] || { echo "Xvfb never started"; exit 1; }
      export DISPLAY=":$(head -1 "$6")" GDK_BACKEND=x11
    else
      gnome-shell --wayland --no-x11 --headless --virtual-monitor 1280x720 \
        --wayland-display "$4" >/dev/null 2>&1 &
      for _ in $(seq 1 100); do [ -S "$XDG_RUNTIME_DIR/$4" ] && break; sleep 0.2; done
      [ -S "$XDG_RUNTIME_DIR/$4" ] || { echo "the headless compositor never started"; exit 1; }
      export WAYLAND_DISPLAY="$4" GDK_BACKEND=wayland
    fi
    NUTFLIX_VIEWER_TEST="$1" NUTFLIX_VIEWER_DATA="$2" "$3"
    echo "EXIT $?"
  ' _ "$json" "$work/app-$2" "$here/target/release/nutflix-viewer" "$display-$2" \
    "$NFX_E2E_DISPLAY" "$work/xdisplay-$2" > "$work/app-$2.log" 2>&1 &
  pids+=($!)
}
check_app() { # tag step
  wait_for "$work/app-$1.log" '^EXIT ' 240 || true
  grep -E '^\{|^RESULT' "$work/app-$1.log" || true
  grep -q '^RESULT PASS' "$work/app-$1.log" && grep -q "\"step\":\"$2\"" "$work/app-$1.log" \
    && grep -q '"step":"nerd-check"' "$work/app-$1.log"
}

start_app false private ",\"rating_root\":\"$npub\",\"general_relays\":[\"$relay\"]"
# Publish once the app is watching, so it sees the seeder's first beacon.
wait_for "$work/app-private.log" '"step":"watching"' 90
"$bin/nutflixd" publish --key "$work/creator.key" --relay "$relay" --package "$work/pkg" \
  --title "Desktop e2e" > /dev/null 2>&1
check_app private played-not-shared || { echo "desktop e2e: FAIL (sharing off)"; exit 1; }
grep -qF "\"$a\"" "$work/app-private/history.json" \
  || { echo "desktop e2e: FAIL (sharing off: not in the history)"; exit 1; }
if grep -qF "\"$a\"" "$work/app-private/kept.json" 2>/dev/null; then
  echo "desktop e2e: FAIL (sharing off: kept)"; exit 1
fi
# With sharing on, the next beacon (within 60 s) names the seeder.
start_app true shared ',"keep_after_s":2'
check_app shared played-and-seeding || { echo "desktop e2e: FAIL (sharing on)"; exit 1; }
grep -qF "\"$a\"" "$work/app-shared/kept.json" \
  || { echo "desktop e2e: FAIL (sharing on: not kept)"; exit 1; }
echo "desktop e2e: PASS"
