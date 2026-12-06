#!/usr/bin/env bash
# Plan 24 STAGE3 — shell commands between rsbinder and the real AOSP stack.
#
#   (a) Android's own `cmd` runs the shell handler of an rsbinder service:
#       arguments, the three descriptors, the exit status, a file opened
#       through `cmd`'s IShellCallback, the default handler, and the uid rule.
#   (b) rsbinder's `shell::run` runs a shell command of a Java system service
#       (`activity`) and receives its output and its result.
#
# rsbinder on both ends would show neither: (a) needs libbinder's
# `IBinder::shellCommand` and `cmd`'s receiver and callback, (b) needs a Java
# `Binder.onShellCommand` sending through `ResultReceiver`.
#
# Prereqs:
#   * a booted AVD (AOSP/google_apis, rootable), SDK >= 29
#   * NDK at $ANDROID_NDK_HOME (default /opt/android-sdk/ndk-bundle),
#     `cargo ndk`, the rustup target for the device's ABI
#   * `adb root` + `setenforce 0`, applied here: the service registers under a
#     name SELinux does not know.
#
# Usage: ./run_shell_cmd_stage3.sh [-s emulator-5554] [-t <abi>]
# Exit 0 when every check passes.

set -euo pipefail

DEVICE=emulator-5554
ABI=""
CPP_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$CPP_DIR/../.." && pwd)"
NDK="${ANDROID_NDK_HOME:-/opt/android-sdk/ndk-bundle}"
DEV_DIR=/data/local/tmp
PROBE=$DEV_DIR/shell_probe
SVC=rsb24.shell
NONE=rsb24.none

while [[ ${1:-} == -* ]]; do
    case "$1" in
        -s) DEVICE="$2"; shift 2 ;;
        -t) ABI="$2"; shift 2 ;;
        *) echo "usage: $0 [-s <device>] [-t <abi>]" >&2; exit 2 ;;
    esac
done
ADB=(adb -s "$DEVICE")

echo "==> checking device $DEVICE"
sdk=$("${ADB[@]}" shell getprop ro.build.version.sdk | tr -d '\r')
[[ "$sdk" -ge 29 ]] || { echo "device $DEVICE is SDK $sdk, expected >= 29"; exit 1; }

case "${ABI:-$("${ADB[@]}" shell getprop ro.product.cpu.abi | tr -d '\r')}" in
    arm64-v8a|aarch64) TRIPLE=aarch64-linux-android ;;
    x86_64)            TRIPLE=x86_64-linux-android ;;
    *) echo "unsupported ABI; pass -t arm64-v8a or -t x86_64" >&2; exit 2 ;;
esac
echo "==> target $TRIPLE (device SDK $sdk)"

echo "==> cross-compiling shell_probe"
( cd "$REPO_ROOT" && ANDROID_NDK_HOME="$NDK" \
    cargo ndk -t "$TRIPLE" --platform 29 build --release -p tests --bin shell_probe )

echo "==> pushing it"
"${ADB[@]}" root >/dev/null 2>&1 || true
"${ADB[@]}" wait-for-device
"${ADB[@]}" shell setenforce 0 >/dev/null 2>&1 || true
"${ADB[@]}" push "$REPO_ROOT/target/$TRIPLE/release/shell_probe" "$DEV_DIR/" >/dev/null
"${ADB[@]}" shell chmod 755 "$PROBE"

PASS=0; FAIL=0
ok()  { PASS=$((PASS+1)); printf '  PASS  %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  FAIL  %s\n' "$*"; }

cleanup() {
    "${ADB[@]}" shell 'pkill -f "[s]hell_probe" 2>/dev/null' >/dev/null 2>&1 || true
    "${ADB[@]}" shell "rm -f $DEV_DIR/rsb24-*" >/dev/null 2>&1 || true
}
trap cleanup EXIT
cleanup

serve() {   # <role> <name>
    local log=$DEV_DIR/rsb24-$2.log
    "${ADB[@]}" shell "$PROBE $1 $2 > $log 2>&1" &
    for _ in $(seq 1 20); do
        if "${ADB[@]}" shell "grep -c '^SERVING $2' $log 2>/dev/null" | tr -d '\r' | grep -qv '^0$'; then
            return 0
        fi
        sleep 0.5
    done
    bad "the probe $1 $2 did not start"
    "${ADB[@]}" shell cat "$log"
    return 1
}

# A transaction that hangs would stall the script instead of failing it.
CALL_TIMEOUT=""
if command -v timeout >/dev/null 2>&1; then CALL_TIMEOUT="timeout 120"; fi

# on_device COMMAND: its stdout and stderr in OUT, followed by a line `rc=<status>`.
on_device() {
    OUT=$($CALL_TIMEOUT "${ADB[@]}" shell "$1 2>&1; echo rc=\$?" < /dev/null | tr -d '\r')
}
# expect WHAT LINES...: OUT is exactly these lines.
expect() {
    local what=$1 want
    shift
    want=$(printf '%s\n' "$@")
    if [ "$OUT" = "$want" ]; then ok "$what"; else
        bad "$what: got '$(tr '\n' '|' <<<"$OUT")', want '$(tr '\n' '|' <<<"$want")'"
    fi
}
has() {   # WHAT PATTERN
    if grep -q -- "$2" <<<"$OUT"; then ok "$1"; else
        bad "$1: '$(tr '\n' '|' <<<"$OUT")' has no '$2'"
    fi
}

echo
echo "=== (a) Android's cmd -> an rsbinder service"
if serve serve "$SVC"; then
    on_device "cmd $SVC echo one -two 'three four'"
    expect "arguments arrive as cmd passed them" one -two 'three four' rc=0
    on_device "cmd $SVC exit 7"
    expect "the handler's code is cmd's exit status" rc=7
    on_device "echo typed | cmd $SVC cat"
    expect "stdin reaches the handler, stdout comes back" typed rc=0
    on_device "cmd $SVC err text"
    expect "stderr comes back" text rc=0
    on_device "cmd $SVC whoami"
    expect "root may call" uid=0 rc=0
    on_device "su shell cmd $SVC whoami"
    expect "the shell uid may call" uid=2000 rc=0
    # An app uid: neither root nor shell. NDK and Java refuse it the same way.
    on_device "su 10123 cmd $SVC whoami"
    has "another uid is refused before the handler" 'Failure calling service'
    if grep -q '^uid=' <<<"$OUT"; then bad "the handler ran for uid 10123"; else
        ok "and the handler did not run"
    fi
    # The text has no newline, so the status follows it on the same line.
    on_device "cd $DEV_DIR && cmd $SVC write rsb24-opened.txt from-the-service && cat rsb24-opened.txt"
    expect "cmd opens the file the handler names, in cmd's directory" from-the-servicerc=0
    on_device "cmd $SVC read $DEV_DIR/rsb24-opened.txt"
    expect "and the handler reads it back through cmd" from-the-servicerc=0
    on_device "cmd $SVC fail"
    # cmd's exit status is the result's low byte: -2 (NAME_NOT_FOUND) is 254.
    expect "a handler's Err is the result, not a failed call" rc=254
    on_device "cmd $SVC panic"
    # The transaction fails with UNKNOWN_ERROR (INT32_MIN), whose low byte, cmd's status, is 0.
    has "a handler that panics ends cmd with the failed call" "Failure calling service $SVC"
    on_device "cmd $SVC echo alive"
    expect "and the service takes the next command" alive rc=0
fi
if serve serve-none "$NONE"; then
    on_device "cmd $NONE anything"
    # -38 (INVALID_OPERATION) is 218.
    expect "a service without a handler says so" 'No shell command implementation.' rc=218
fi

echo
echo "=== (b) rsbinder's run -> a Java system service"
on_device "$PROBE call activity help"
has "the Java handler's output arrives" 'Activity manager (activity) commands'
has "and its result" '^RESULT 0$'
on_device "$PROBE call activity no-such-command-rsb24"
has "an unknown command's result arrives too" '^RESULT -1$'
on_device "$PROBE call rsb24.absent x"
has "a name that is not registered is an error" 'RESULT ERROR NameNotFound'

printf '\n==== Plan 24 STAGE3: %d passed, %d failed ====\n' "$PASS" "$FAIL"
[ "$FAIL" -eq 0 ]
