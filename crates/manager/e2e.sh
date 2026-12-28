#!/usr/bin/env bash
# The manager over real nodes (tests/node.rs): a clip is packaged with nutflix-package; the
# window, drawn headless, makes a creator key on one nutflixd and publishes the package
# there, finds it from a second one by the creator's npub, downloads and seeds it there,
# removes it with its files, and is told when nobody seeds it any more. About two minutes
# once it is built, one of them the node's own wait for a seeder.
#
# It needs ffmpeg, and it runs in a Kata VM (kata-run), not on a laptop. Everything it writes
# is in a directory of its own, removed at the end.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
crates=$(cd "$here/.." && pwd)
work=$(mktemp -d "${TMPDIR:-/tmp}/nutflix-manager-e2e-XXXXXX")
trap 'rm -rf "$work"' EXIT
# The node refuses a package that others may write to.
umask 022

cargo build --locked --manifest-path "$crates/Cargo.toml" -p nutflixd -p nfx-media --bins
# Whole, wherever it was built: the test runs in a directory of its own.
bin=$(cd "${CARGO_TARGET_DIR:-$crates/target}/debug" && pwd)
ffmpeg -hide_banner -loglevel error -f lavfi -i testsrc2=size=640x360:rate=30 \
  -f lavfi -i sine=frequency=440:sample_rate=48000 -t 6 -c:v libx264 -preset ultrafast \
  -pix_fmt yuv420p -c:a aac "$work/clip.mp4"
"$bin/nutflix-package" "$work/clip.mp4" --video nfx:testnet:1:manager-e2e-clip \
  --out "$work/clip.pkg" --preset veryfast > /dev/null

NUTFLIX_E2E_NODE="$bin/nutflixd" NUTFLIX_E2E_PACKAGE="$work/clip.pkg" NUTFLIX_E2E_WORK="$work" \
  cargo test --locked --manifest-path "$here/Cargo.toml" --test node -- --ignored --nocapture
echo "manager e2e: PASS"
