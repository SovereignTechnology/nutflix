#!/usr/bin/env bash
# The window as its user starts it, on a display with no screen: Xvfb for X11, weston for
# Wayland. It is seen to give up what it does not need before it connects to the display, to
# start no program after that, and to be drawn all the same; and a window that only offers to
# start a node is seen to open again, in its sandbox, once one listens. What the kernel then
# refuses the window is tried in tests/sandbox.rs.
#
# It needs xvfb, weston, strace, imagemagick and Mesa's software drivers, and it runs in a Kata
# VM (kata-run), not on a laptop. With WINDOW_SHOTS set to a directory, pictures are left there.
#
# window.sh [x11|offer|wayland]...: these alone; all three without one.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d "${TMPDIR:-/tmp}/nutflix-window-XXXXXX")
started=()
trap 'kill "${started[@]}" 2>/dev/null || true; wait; rm -rf "$work"' EXIT

cargo build --locked --manifest-path "$here/Cargo.toml" --bin nutflix-manager
bin=${CARGO_TARGET_DIR:-$here/target}/debug/nutflix-manager
unset DISPLAY WAYLAND_DISPLAY WAYLAND_SOCKET XAUTHORITY XDG_STATE_HOME
export HOME=$work/home XDG_RUNTIME_DIR=$work/run LIBGL_ALWAYS_SOFTWARE=1
install -d -m 0700 "$HOME" "$XDG_RUNTIME_DIR"

fail() {
    echo "window: FAIL: $*" >&2
    tail -n 30 "$work"/*.said >&2 || true
    echo "refused by the kernel, if anything:" >&2
    grep -hE ' = -1 E(ACCES|PERM) ' "$work"/*.calls | sed 's/^[0-9]* *//' | sort | uniq -c | tail -n 40 >&2 || true
    exit 1
}

# until_true SECONDS WHAT COMMAND...
until_true() {
    local end=$((SECONDS + $1)) what=$2
    shift 2
    until "$@"; do
        [ "$SECONDS" -lt "$end" ] || fail "$what"
        sleep 0.5
    done
}

# The window keeps other programs out of its memory, where the names in its calls are. strace
# may read them all the same in a user namespace of its own; without one it writes numbers.
own_space=()
if unshare --user --map-root-user true 2>/dev/null; then
    own_space=(unshare --user --map-root-user)
else
    echo "window: no user namespaces here: the names in its calls are not seen"
fi

# The window NAME with its options, its calls written down.
window() {
    local name=$1
    shift
    # With -o it would ignore the signal that ends it, and the window with it, but for -I 2.
    "${own_space[@]}" strace -I 2 -f -qq --signal=none -s 200 -o "$work/$name.calls" \
        -e trace=landlock_restrict_self,seccomp,execve,socket,connect,openat "$bin" "$@" >"$work/$name.said" 2>&1 &
    window=$!
    started+=("$window")
}

confined() { grep -qs 'landlock_restrict_self(.*= 0$' "$work/$1.calls" && grep -q 'seccomp(.*= 0$' "$work/$1.calls"; }
# The program strace started has started one in its own place.
again() { awk 'NR == 1 { me = $1 } $1 == me && /execve(\(| resumed>).*= 0$/ { n++ } END { exit !(n > 1) }' "$work/$1.calls"; }
# More than the few colours of an empty screen.
drawn() { [ "$(import -display :77 -window root png:- 2>/dev/null | identify -format %k - 2>/dev/null || echo 0)" -gt 20 ]; }
# The window's own surface was given a picture, and shown with it. It is shown once before it has
# one, only to ask for its size.
pictured() {
    awk '
        match($0, /get_xdg_surface\([^,]*, wl_surface[@#][0-9]+\)/) {
            window = substr($0, RSTART, RLENGTH - 1)
            sub(/.*, /, "", window)
        }
        window == "" { next }
        index($0, window ".attach(") { picture = !index($0, window ".attach(nil") }
        picture && index($0, window ".commit()") { shown = 1; exit }
        END { exit !shown }
    ' "$work/$1.said"
}
shot() { [ -z "${WINDOW_SHOTS:-}" ] || import -display :77 -window root "$WINDOW_SHOTS/$1.png"; }

# What the calls written down say, from the last start of the program on. One that another
# thread's call came in between of is written on two lines, the first without its outcome.
# Where the names in them are not seen, no connection at all may be made before the sandbox: what
# the window does there is look whether a node listens, by a call that never connects.
right_order() { # NAME DISPLAY'S-SOCKET
    awk -v socket="$2" '
        /execve(\(| resumed>).*= 0$/ {
            if (confined) wrong = wrong "\nstarted after: " $0
            else { paths = calls = shown = 0; wrong = "" }
        }
        /landlock_restrict_self\(.*= 0$/ { paths = 1 }
        /seccomp\(.*= 0$/ { calls = 1 }
        { confined = paths && calls }
        /connect\(/ {
            named = index($0, socket)
            hidden = /connect\([0-9]+, 0x/ && /= 0$|unfinished/
            if ((named || hidden) && !confined) wrong = wrong "\nconnected before: " $0
            if (named && /= 0$|unfinished/ || hidden) shown = 1
        }
        END {
            if (!confined) wrong = wrong "\nnever confined"
            if (!shown) wrong = wrong "\nnever connected"
            if (wrong) { print substr(wrong, 2); exit 1 }
        }
    ' "$work/$1.calls" || fail "$1: not in the right order"
    echo "window: $1: in its sandbox, then on the display"
    # For whoever changes what the window may read: what it asked for and was refused.
    sed -n -e "s/.*openat([^\"]*\(\"[^\"]*\"\).* EACCES .*/\1/p" \
        -e "s/.*\(socket(.*)\) .* EACCES .*/\1/p" "$work/$1.calls" | sort | uniq -c | sed "s/^/window: $1: refused/"
}

x11_display() {
    [ -z "${DISPLAY:-}" ] || return 0
    Xvfb :77 -screen 0 1280x800x24 >"$work/xvfb.said" 2>&1 &
    started+=($!)
    until_true 20 "no X11 display" test -S /tmp/.X11-unix/X77
    export DISPLAY=:77
}

try_x11() {
    x11_display
    window x11 --demo
    until_true 60 "x11: never confined" confined x11
    until_true 60 "x11: nothing drawn" drawn
    sleep 2
    kill -0 "$window" 2>/dev/null || fail "x11: it ended by itself"
    shot x11
    right_order x11 /tmp/.X11-unix/X77
    kill "$window"
    wait "$window" || true
}

# With no node there: the offer alone, outside a sandbox.
try_offer() {
    x11_display
    window offer
    until_true 60 "offer: nothing drawn" drawn
    sleep 2
    kill -0 "$window" 2>/dev/null || fail "offer: it ended by itself"
    if confined offer; then fail "offer: a window that starts programs is in a sandbox"; fi
    shot offer
    # A stand-in that listens where the own node does, and answers nothing.
    own=$HOME/.local/state/nutflix-manager/run
    install -d -m 0700 "$own"
    perl -MIO::Socket::UNIX -e '$s = IO::Socket::UNIX->new(Local => $ARGV[0], Listen => 4) or die $!; sleep 600' "$own/control.sock" &
    started+=($!)
    until_true 20 "offer: it did not open again" again offer
    until_true 60 "offer: opened again outside a sandbox" confined offer
    until_true 60 "offer: nothing drawn once opened again" drawn
    sleep 2
    kill -0 "$window" 2>/dev/null || fail "offer: it ended by itself once opened again"
    shot again
    right_order offer /tmp/.X11-unix/X77
    kill "$window"
    wait "$window" || true
}

try_wayland() {
    unset DISPLAY
    local socket=$XDG_RUNTIME_DIR/wayland-77 backend weston end=$((SECONDS + 40))
    # Its newer versions know what draws nothing by the first name, the older by the second.
    for backend in headless headless-backend.so; do
        weston "--backend=$backend" --socket=wayland-77 --idle-time=0 >>"$work/weston.said" 2>&1 &
        weston=$!
        started+=("$weston")
        until [ -S "$socket" ] || ! kill -0 "$weston" 2>/dev/null || [ "$SECONDS" -ge "$end" ]; do sleep 0.2; done
        [ ! -S "$socket" ] || break
    done
    [ -S "$socket" ] || fail "no Wayland display"
    export WAYLAND_DISPLAY=wayland-77 WAYLAND_DEBUG=client
    window wayland --demo
    until_true 60 "wayland: never confined" confined wayland
    until_true 60 "wayland: nothing drawn" pictured wayland
    sleep 2
    kill -0 "$window" 2>/dev/null || fail "wayland: it ended by itself"
    right_order wayland "$socket"
    kill "$window"
    wait "$window" || true
    unset WAYLAND_DISPLAY WAYLAND_DEBUG
}

[ "$#" -gt 0 ] || set -- x11 offer wayland
for part; do
    case $part in
    x11 | offer | wayland) "try_$part" ;;
    *) fail "no such part: $part" ;;
    esac
done
echo "manager window: PASS ($*)"
