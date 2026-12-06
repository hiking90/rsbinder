#!/usr/bin/env bash
# Plan 6-6: `rsb access` (AOSP checkServiceAccess) against an rsb_hub with no
# policy file, on the kernel driver or on the broker.
#
#   cargo build -p rsbinder-tools --bin rsb_hub --bin rsb
#   ./tests/scripts/run_access_ac.sh
#
# With `RSB_HUB_ARGS` naming `--socket`, hub and caller use the broker, as
# scripts/run_broker_suite.sh runs it. The hub runs --insecure-allow-all, so
# what is checked is what holds without a policy: the transaction and its
# reply on this transport, the refusals that are not the policy's, and the
# exit statuses. What a policy grants is in run_hub_policy_ac.sh, which needs
# the kernel driver.
set -u

cd "$(dirname "$0")/../.." || exit 1

HUB=./target/debug/rsb_hub
RSB=./target/debug/rsb
TMP=$(mktemp -d "${TMPDIR:-/tmp}/rsb66.XXXXXX")
OUT=$TMP/out
PASS=0; FAIL=0
HUB_PID=

ok()  { PASS=$((PASS+1)); printf '  PASS  %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  FAIL  %s\n' "$*"; }

cleanup() {
    [ -n "$HUB_PID" ] && kill "$HUB_PID" 2>/dev/null && wait "$HUB_PID" 2>/dev/null
    rm -rf "$TMP"
}
trap cleanup EXIT

# The caller takes the socket the hub was told to serve on.
SOCKET=()
TRANSPORT=kernel
for word in ${RSB_HUB_ARGS:-}; do
    case "$word" in --socket|--socket=*) SOCKET=("$word"); TRANSPORT=broker ;; esac
done

RUST_LOG=info $HUB ${RSB_HUB_ARGS:-} --insecure-allow-all > "$TMP/hub.log" 2>&1 &
HUB_PID=$!
# Up is this hub's own `serving on` line, logged once it holds handle 0:
# `rsb check manager` would be answered by another hub on the same device.
SERVING="rsb_hub: serving on"
for _ in $(seq 1 50); do
    grep -q "$SERVING" "$TMP/hub.log" && break
    kill -0 "$HUB_PID" 2>/dev/null || break
    sleep 0.1
done
if ! grep -q "$SERVING" "$TMP/hub.log"; then
    echo "run_access_ac: rsb_hub did not come up"; cat "$TMP/hub.log"; exit 1
fi

# A hub on a host with SELinux refuses an empty sidName; its value is not judged.
SID_ARGS=
[ -e /sys/fs/selinux/enforce ] && SID_ARGS="--sid u:r:any:s0"

# ask WANT_RC WHAT ARGS...: `rsb access ARGS`, its output in OUT.
ask() {
    local want=$1 what=$2 rc sid=$SID_ARGS
    shift 2
    case " $* " in *" --sid "*) sid= ;; esac
    # shellcheck disable=SC2086
    $RSB "${SOCKET[@]}" access $sid "$@" > "$OUT" 2>&1
    rc=$?
    if [ "$rc" = "$want" ]; then ok "$what"; else
        bad "$what (exit $rc, want $want: $(head -2 "$OUT" | tr '\n' '|'))"
    fi
}
says() { if grep -q -- "$1" "$OUT"; then ok "$2"; else bad "$2 (no '$1' in: $(head -2 "$OUT"))"; fi; }

echo "=== rsb access on the $TRANSPORT transport"
for permission in add find list; do
    ask 0 "with no policy, uid 0 may $permission" 0 "$permission" rsb66.any
    ask 0 "and so may uid 12345" 12345 "$permission" rsb66.any
done
says "uid 12345 list rsb66.any: allowed" "the answer names what was asked"
ask 0 "--sid and --pid are carried" --sid u:r:any:s0 --pid 4321 1000 find rsb66.any
ask 1 "the uid of an unmapped sender is denied under any policy" 4294967295 find rsb66.any
says ": denied" "and that is an answer, exit 1"
ask 0 "the hub's own name is asked about like any other" 0 find manager
ask 2 "an empty name is refused, exit 2" 0 find ""
says "incomplete arguments" "as AOSP words it"
ask 2 "an unknown permission is a usage error" 0 read rsb66.any
ask 2 "a uid that is not a number is a usage error" root find rsb66.any

printf '\n==== Plan 6-6 rsb access (%s): %d passed, %d failed ====\n' "$TRANSPORT" "$PASS" "$FAIL"
[ "$FAIL" -eq 0 ]
