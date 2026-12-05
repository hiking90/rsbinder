#!/usr/bin/env bash
# Shell commands between uids (plan 24 AC-24.4, AC-24.17).
#
#   tests/container/ac_shell_uid.sh
#
# A service refuses a shell command from another uid, and `rsb_service cmd` opens a file for a
# service of another uid only with --allow-open. Both need three uids: a container, as root.
# Exit 77 when docker is not available, unless RSB_CONTAINER_REQUIRED=1. Needs
# target/debug/{rsb_device,rsb_hub,rsb_service,shell_probe}.
set -u

cd "$(dirname "$0")/../.." || exit 1
RUN=tests/container/run.sh
PASS=0
FAIL=0

ok() {
    PASS=$((PASS + 1))
    echo "  PASS  $*"
}
bad() {
    FAIL=$((FAIL + 1))
    echo "  FAIL  $*"
}
want() { # WHAT PATTERN
    if grep -q -- "$2" <<<"$OUT"; then ok "$1"; else bad "$1 (no '$2')"; fi
}

# Every step prints one `STEP name: ...` line, so one container serves the whole script.
OUT=$("$RUN" --as-root -- sh -c '
    HUB=target/debug/rsb_hub
    SVC=target/debug/rsb_service
    PROBE=target/debug/shell_probe
    as_uid() { uid=$1; shift; setpriv --reuid="$uid" --regid="$uid" --clear-groups -- "$@"; }
    step() { # NAME COMMAND...: its status and both outputs on one line
        name=$1; shift
        "$@" >/tmp/step.out 2>&1
        echo "STEP $name: rc=$? $(tr "\n" " " </tmp/step.out)"
    }

    as_uid 1000 $HUB --insecure-allow-all 2>/tmp/hub.err &
    n=0
    until $SVC check manager >/dev/null 2>&1; do
        n=$((n + 1)); [ "$n" -lt 100 ] || { echo "STEP hub: DOWN $(cat /tmp/hub.err)"; exit 0; }
        sleep 0.1
    done
    as_uid 1000 $PROBE serve p24.uid >/tmp/probe.out 2>&1 &
    n=0
    until grep -q "^SERVING" /tmp/probe.out; do
        n=$((n + 1)); [ "$n" -lt 100 ] || { echo "STEP probe: DOWN $(cat /tmp/probe.out)"; exit 0; }
        sleep 0.1
    done

    step "own uid" as_uid 1000 $SVC cmd p24.uid whoami
    step "root" $SVC cmd p24.uid whoami
    step "another uid" as_uid 1001 $SVC cmd p24.uid whoami

    step "root, file" $SVC cmd p24.uid write /tmp/by-root.txt text
    echo "STEP root, file left: $(ls /tmp/by-root.txt 2>&1)"
    step "root, allowed" $SVC cmd --allow-open p24.uid write /tmp/by-root.txt text
    echo "STEP root, allowed left: $(stat -c "%u %s" /tmp/by-root.txt 2>&1)"
    step "own uid, file" as_uid 1000 $SVC cmd p24.uid write /tmp/by-user.txt text
    echo "STEP own uid, file left: $(stat -c "%u %s" /tmp/by-user.txt 2>&1)"
    echo "STEP done"
' 2>&1)
status=$?
if [ "$status" = 77 ]; then
    echo "docker is not available"
    exit 77
fi
if [ "$status" != 0 ] || ! grep -q "^STEP done" <<<"$OUT"; then
    echo "$OUT"
    echo "the container run failed (exit $status)"
    exit 1
fi

want "the service's own uid runs a command" "^STEP own uid: rc=0 uid=1000"
want "root runs a command" "^STEP root: rc=0 uid=0"
want "another uid is refused: exit 255" "^STEP another uid: rc=255 "
want "and is told the service refused" "^STEP another uid: .*p24.uid refused the command"
want "root does not open a file for a service of another uid" "^STEP root, file: rc=3 "
want "and says which option would" "^STEP root, file: .*--allow-open"
want "nothing was created" "^STEP root, file left: .*No such file"
want "with --allow-open root opens it" "^STEP root, allowed: rc=0 "
want "as root's file, written by the service" "^STEP root, allowed left: 0 4"
want "the same uid needs no option" "^STEP own uid, file: rc=0 "
want "and the file is that uid's" "^STEP own uid, file left: 1000 4"

echo "==== shell uid AC: $PASS passed, $FAIL failed ===="
[ "$FAIL" = 0 ] || { echo "$OUT"; exit 1; }
