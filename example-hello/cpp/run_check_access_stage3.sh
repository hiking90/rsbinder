#!/usr/bin/env bash
# Plan 6-6 STAGE3 — checkServiceAccess against Android's own servicemanager.
#
# rsbinder's client asks the device's servicemanager whether another identity
# may add, find or list. rsbinder on both ends (rsb_hub) shows neither the
# CallerContext parcelable as libbinder reads it nor AOSP's refusals, whose
# messages `rsb access` turns into its exit status.
#
# The method is in servicemanager from android-16.0.0_r3. A device without it
# answers UNKNOWN_TRANSACTION, and that is checked instead: the two kinds of
# Android 16 share SDK 36, so the script asks first and says which it found.
# `-e has` or `-e lacks` makes the other kind a failure.
#
# Prereqs:
#   * a booted AVD (AOSP/google_apis, rootable), SDK >= 36
#   * NDK at $ANDROID_NDK_HOME (default /opt/android-sdk/ndk-bundle),
#     `cargo ndk`, the rustup target for the device's ABI
#   * `adb root`, applied here. SELinux is switched to enforcing for the
#     denial and put back as it was.
#
# Usage: ./run_check_access_stage3.sh [-s emulator-5554] [-t <abi>] [-e has|lacks]
# Exit 0 when every check passes.

set -euo pipefail

DEVICE=emulator-5554
ABI=""
EXPECT=""
CPP_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$CPP_DIR/../.." && pwd)"
NDK="${ANDROID_NDK_HOME:-/opt/android-sdk/ndk-bundle}"
DEV_DIR=/data/local/tmp
PROBE=$DEV_DIR/access_probe
RSB=$DEV_DIR/rsb

while [[ ${1:-} == -* ]]; do
    case "$1" in
        -s) DEVICE="$2"; shift 2 ;;
        -t) ABI="$2"; shift 2 ;;
        -e) EXPECT="$2"; shift 2 ;;
        *) echo "usage: $0 [-s <device>] [-t <abi>] [-e has|lacks]" >&2; exit 2 ;;
    esac
done
ADB=(adb -s "$DEVICE")

echo "==> checking device $DEVICE"
sdk=$("${ADB[@]}" shell getprop ro.build.version.sdk | tr -d '\r')
[[ "$sdk" -ge 36 ]] || { echo "device $DEVICE is SDK $sdk, expected >= 36"; exit 1; }
build=$("${ADB[@]}" shell getprop ro.build.id | tr -d '\r')

case "${ABI:-$("${ADB[@]}" shell getprop ro.product.cpu.abi | tr -d '\r')}" in
    arm64-v8a|aarch64) TRIPLE=aarch64-linux-android ;;
    x86_64)            TRIPLE=x86_64-linux-android ;;
    *) echo "unsupported ABI; pass -t arm64-v8a or -t x86_64" >&2; exit 2 ;;
esac
echo "==> target $TRIPLE (device SDK $sdk, build $build)"

echo "==> cross-compiling access_probe and rsb"
( cd "$REPO_ROOT" && ANDROID_NDK_HOME="$NDK" \
    cargo ndk -t "$TRIPLE" --platform 29 build --release -p tests --bin access_probe &&
  ANDROID_NDK_HOME="$NDK" \
    cargo ndk -t "$TRIPLE" --platform 29 build --release -p rsbinder-tools --bin rsb )

echo "==> pushing them"
"${ADB[@]}" root >/dev/null 2>&1 || true
"${ADB[@]}" wait-for-device
"${ADB[@]}" push "$REPO_ROOT/target/$TRIPLE/release/access_probe" "$DEV_DIR/" >/dev/null
"${ADB[@]}" push "$REPO_ROOT/target/$TRIPLE/release/rsb" "$DEV_DIR/" >/dev/null
"${ADB[@]}" shell chmod 755 "$PROBE" "$RSB"

PASS=0; FAIL=0
ok()  { PASS=$((PASS+1)); printf '  PASS  %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  FAIL  %s\n' "$*"; }

WAS_ENFORCING=$("${ADB[@]}" shell getenforce | tr -d '\r')
cleanup() {
    if [ "$WAS_ENFORCING" = Enforcing ]; then
        "${ADB[@]}" shell setenforce 1 >/dev/null 2>&1 || true
    else
        "${ADB[@]}" shell setenforce 0 >/dev/null 2>&1 || true
    fi
    "${ADB[@]}" shell "rm -f $PROBE $RSB" >/dev/null 2>&1 || true
}
trap cleanup EXIT

CALL_TIMEOUT=""
if command -v timeout >/dev/null 2>&1; then CALL_TIMEOUT="timeout 120"; fi

# on_device COMMAND: its stdout and stderr in OUT, followed by a line `rc=<status>`.
on_device() {
    OUT=$($CALL_TIMEOUT "${ADB[@]}" shell "$1 2>&1; echo rc=\$?" < /dev/null | tr -d '\r')
}
# probe SID PID UID NAME PERMISSION: the probe's RESULT line in OUT.
probe() {
    on_device "$PROBE '$1' $2 $3 '$4' '$5'"
    OUT=$(grep '^RESULT' <<<"$OUT" || true)
}
is() {   # WHAT WANT: OUT is exactly WANT
    if [ "$OUT" = "$2" ]; then ok "$1"; else bad "$1: got '$OUT', want '$2'"; fi
}
has() {   # WHAT PATTERN
    if grep -q -- "$2" <<<"$OUT"; then ok "$1"; else
        bad "$1: '$(tr '\n' '|' <<<"$OUT")' has no '$2'"
    fi
}

SU=u:r:su:s0
probe "$SU" 0 0 adb find
case "$OUT" in
    "RESULT TRANSACTION UnknownTransaction") KIND=lacks ;;
    *) KIND=has ;;
esac
echo
echo "=== this servicemanager $KIND checkServiceAccess (build $build)"
if [ -n "$EXPECT" ] && [ "$EXPECT" != "$KIND" ]; then
    bad "expected a servicemanager that $EXPECT the method"
fi

if [ "$KIND" = lacks ]; then
    for permission in find list add; do
        probe "$SU" 0 0 adb "$permission"
        is "$permission is answered UNKNOWN_TRANSACTION" "RESULT TRANSACTION UnknownTransaction"
    done
    on_device "$RSB access --sid $SU 0 find adb"
    has "rsb access exits 2: no answer" '^rc=2$'
    has "and says the method is missing" 'does not have the method'
else
    "${ADB[@]}" shell setenforce 0 >/dev/null
    # AOSP NdkBinder.CheckServiceAccessOk: su has every service.
    for permission in find list add; do
        probe "$SU" 0 0 adb "$permission"
        is "su may $permission adb" "RESULT true"
    done
    probe "" 0 0 adb find
    has "an empty sidName is refused" '^RESULT EXCEPTION Security .*incomplete arguments'
    probe "$SU" 0 0 "" find
    has "an empty name is refused" '^RESULT EXCEPTION Security .*incomplete arguments'
    # The asker's own check fails first for a permission that is none, and is what is reported.
    probe "$SU" 0 0 adb read
    is "an unknown permission is the asker's refusal, not EX_ILLEGAL_ARGUMENT" \
        "RESULT EXCEPTION Security Caller is not allowed to delegate this check to servicemanager."
    on_device "$RSB access --sid $SU 0 find adb"
    has "rsb access exits 0 for su" '^rc=0$'
    has "and prints the answer" 'uid 0 find adb: allowed'
    on_device "$RSB access 0 find adb"
    has "rsb access without --sid exits 2: the question was refused" '^rc=2$'

    # AOSP NdkBinder.CheckServiceAccessNotOk: a denial needs enforcing SELinux.
    probe u:r:some_unknown_sid:s0 0 0 adb find
    is "permissive: an unknown context is not denied" "RESULT true"
    "${ADB[@]}" shell setenforce 1 >/dev/null
    probe u:r:some_unknown_sid:s0 0 0 adb find
    is "enforcing: an unknown context is denied, in AOSP's words" \
        "RESULT EXCEPTION Security SELinux denied."
    probe u:r:untrusted_app:s0 0 10123 adb add
    is "enforcing: an app's context may not add" "RESULT EXCEPTION Security SELinux denied."
    probe "$SU" 0 0 adb find
    is "enforcing: su still may" "RESULT true"
    on_device "$RSB access --sid u:r:some_unknown_sid:s0 0 find adb"
    has "rsb access exits 1: the identity is denied" '^rc=1$'
    has "and prints the answer" 'uid 0 find adb: denied'
fi

printf '\n==== Plan 6-6 STAGE3 (SDK %s, %s the method): %d passed, %d failed ====\n' \
    "$sdk" "$KIND" "$PASS" "$FAIL"
[ "$FAIL" -eq 0 ]
