#!/usr/bin/env bash
# M1 of decision record 0115, in a disposable Debian VM run as root: build four relays, start
# them on loopback, run m1.mjs against them. Nothing here talks to a public Nostr relay.
#
#   bash spec/lab/stored-beacons/m1.sh
#
# Relays: strfry at release 1.1.3 and at master, nostr-rs-relay 0.9.0 (another family), and
# nfxd's embedded relay built from this checkout. strfry and nostr-rs-relay run with their
# default configuration except for the port and the data directory.
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../../.." && pwd)
work=${M1_WORK:-/tmp/m1-stored-beacons}
STRFRY_RELEASE=${STRFRY_RELEASE:-1.1.3}
STRFRY_HEAD=${STRFRY_HEAD:-master}
NRR_TAG=${NRR_TAG:-0.9.0}
log() { printf '== %s %s\n' "$(date -u +%H:%M:%S)" "$*"; }
rm -rf "$work" && mkdir -p "$work" || exit 1

log "packages"
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq >"$work/apt.log" 2>&1 &&
  apt-get install -y -qq --no-install-recommends git g++ make pkg-config libtool ca-certificates \
    libssl-dev zlib1g-dev liblmdb-dev libflatbuffers-dev libsecp256k1-dev libzstd-dev \
    libyaml-perl libtemplate-perl libregexp-grammars-perl protobuf-compiler >>"$work/apt.log" 2>&1 ||
  { tail -20 "$work/apt.log"; exit 1; }
node --version

relays=()
missing=0 # a relay that does not build or start fails the run
wait_port() { # <port>: up to 60 s for a listener
  for _ in $(seq 60); do (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null && return 0; sleep 1; done
  return 1
}

run_strfry() { # <name> <ref> <port>
  local d=$work/$1
  log "strfry $2: build"
  git clone -q https://github.com/hoytech/strfry "$d" && git -C "$d" checkout -q "$2" &&
    git -C "$d" submodule update -q --init &&
    (cd "$d" && make setup-golpe && make -j6) >"$d.build.log" 2>&1 ||
    { tail -30 "$d.build.log"; log "strfry $2: build FAILED"; return 1; }
  log "strfry $2 = $(git -C "$d" rev-parse HEAD) ($(git -C "$d" describe --tags --always))"
  mkdir -p "$d/db"
  sed -e "s|^db = .*|db = \"$d/db/\"|" -e "s|^\( *\)port = 7777|\1port = $3|" \
    -e 's|^\( *\)nofiles = .*|\1nofiles = 0|' "$d/strfry.conf" >"$d/lab.conf"
  grep -E '^db =|^ *(bind|port|nofiles) =' "$d/lab.conf"
  (cd "$d" && exec ./strfry --config=lab.conf relay >"$d.relay.log" 2>&1) &
  wait_port "$3" && relays+=("$1=ws://127.0.0.1:$3") || { tail -20 "$d.relay.log"; return 1; }
}

nostr_rs_relay() { # <port>
  local d=$work/nostr-rs-relay
  log "nostr-rs-relay $NRR_TAG: build"
  export CARGO_TARGET_DIR="$repo/target/lab/nostr-rs-relay"
  git clone -q --depth 1 --branch "$NRR_TAG" https://github.com/scsibug/nostr-rs-relay "$d" || return 1
  if ! (cd "$d" && cargo build -q --release --locked) >"$d.build.log" 2>&1; then
    # an old lockfile can pin crates today's compiler rejects; say so, and build with updates
    log "nostr-rs-relay: --locked build failed (tail below); retrying after cargo update"
    tail -8 "$d.build.log"
    (cd "$d" && cargo update -q && cargo build -q --release) >"$d.build.log" 2>&1 ||
      { tail -30 "$d.build.log"; log "nostr-rs-relay: build FAILED"; return 1; }
  fi
  unset CARGO_TARGET_DIR
  mkdir -p "$d-data"
  cat >"$d.toml" <<EOF
[info]
relay_url = "ws://127.0.0.1:$1/"
name = "m1-lab"
[database]
data_directory = "$d-data"
[network]
address = "127.0.0.1"
port = $1
EOF
  ("$repo/target/lab/nostr-rs-relay/release/nostr-rs-relay" --config "$d.toml" >"$d.relay.log" 2>&1) &
  wait_port "$1" && relays+=("nostr-rs-relay-$NRR_TAG=ws://127.0.0.1:$1") || { tail -20 "$d.relay.log"; return 1; }
}

nfxd() { # <port>
  log "nfxd: build from this checkout ($(git -C "$repo" rev-parse --short HEAD 2>/dev/null || echo snapshot))"
  export CARGO_TARGET_DIR="$repo/target/lab/nfxd"
  (cd "$repo/crates" && cargo build -q --locked -p nfxd) >"$work/nfxd.build.log" 2>&1 ||
    { tail -30 "$work/nfxd.build.log"; log "nfxd: build FAILED"; return 1; }
  unset CARGO_TARGET_DIR
  mkdir -p "$work/nfxd-store"
  ("$repo/target/lab/nfxd/debug/nfxd" run --store "$work/nfxd-store" --embed-relay "127.0.0.1:$1" \
    --namespace nfx:lab-stored-beacons:1 >"$work/nfxd.log" 2>&1) &
  wait_port "$1" && relays+=("nfxd-embedded=ws://127.0.0.1:$1") || { tail -20 "$work/nfxd.log"; return 1; }
}

run_strfry "strfry-$STRFRY_RELEASE" "$STRFRY_RELEASE" 7771 || missing=$((missing + 1))
run_strfry "strfry-$STRFRY_HEAD" "$STRFRY_HEAD" 7772 || missing=$((missing + 1))
nostr_rs_relay 7773 || missing=$((missing + 1))
nfxd 7774 || missing=$((missing + 1))

log "relays up: ${relays[*]}"
[ "${#relays[@]}" -gt 0 ] || exit 1
node "$here/m1.mjs" "${relays[@]}"
rc=$?
# M3's code against the lab relays, 30 times faster (its timings mean nothing here; its stop
# rules, counts and polls run as they will on public relays). Off with M1_REHEARSE_M3=0.
if [ "${M1_REHEARSE_M3:-1}" = 1 ]; then
  log "M3 rehearsal"
  node "$here/m3.mjs" --plan
  lab=$(printf '%s\n' "${relays[@]}" | sed 's/^[^=]*=//' | paste -sd, -)
  node "$here/m3.mjs" --lab "$lab" --speed 30 --allow-prior || rc=1
fi
log "relay logs: error lines"
grep -h -i -E 'error|panic|fatal' "$work"/*.relay.log "$work/nfxd.log" 2>/dev/null | sort | uniq -c | sort -rn | head -20
log "result: ${#relays[@]} of 4 relays measured, $missing missing, exit $((rc || missing ? 1 : 0))"
[ "$missing" = 0 ] || rc=1
exit $rc
