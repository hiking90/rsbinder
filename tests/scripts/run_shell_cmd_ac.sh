#!/usr/bin/env bash
# Plan 24: `rsb_service cmd` against a service's shell handler, across a real
# binder transaction (AC-24.2, .3, .7, .8, .9, .12, .15, .16).
#
# The caller's stdin, stdout and stderr cross as descriptors, the result comes
# back as a oneway call into the caller, and a file the handler asks for is
# opened by the caller: each needs two processes.
#
#   cargo build -p rsbinder-tools --bin rsb_hub --bin rsb_service
#   cargo build -p tests --bin shell_probe
#   ./tests/scripts/run_shell_cmd_ac.sh
#
# Starts and stops its own hub, so run it with nothing else holding handle 0.
# With `RSB_HUB_ARGS` naming `--socket`, hub and callers use the broker. The
# cases that need a second uid are in tests/container/ac_shell_uid.sh.
set -u

cd "$(dirname "$0")/../.." || exit 1

HUB=./target/debug/rsb_hub
SERVICE=./target/debug/rsb_service
PROBE=./target/debug/shell_probe
TMP=target/tmp/shell-cmd-ac
# How many times a service that answers and exits at once is called (AC-24.16).
BYE_RUNS=${BYE_RUNS:-20}
PASS=0; FAIL=0

note() { printf '\n=== %s\n' "$*"; }
ok()   { PASS=$((PASS+1)); printf '  PASS  %s\n' "$*"; }
bad()  { FAIL=$((FAIL+1)); printf '  FAIL  %s\n' "$*"; }

cleanup() {
    pkill -f '[t]arget/debug/shell_probe' 2>/dev/null
    pkill -f '[t]arget/debug/rsb_hub' 2>/dev/null
}
trap cleanup EXIT
cleanup; sleep 1

for b in "$HUB" "$SERVICE" "$PROBE"; do
    [ -x "$b" ] || { echo "missing $b — see the header for the build commands"; exit 1; }
done
rm -rf "$TMP"; mkdir -p "$TMP" || exit 1

# The hub's `--socket[=PATH]` is the caller's too; its other options are not.
SVC_ARGS=()
for word in ${RSB_HUB_ARGS:-}; do
    case "$word" in --socket|--socket=*) SVC_ARGS+=("$word") ;; esac
done

RUST_LOG=info nohup $HUB ${RSB_HUB_ARGS:-} --insecure-allow-all > "$TMP/hub.log" 2>&1 &
HUB_PID=$!; disown 2>/dev/null; sleep 2
kill -0 "$HUB_PID" 2>/dev/null || { echo "hub did not start"; cat "$TMP/hub.log"; exit 1; }

# serve ROLE NAME: a probe of that role, registered before this returns.
serve() {
    : > "$TMP/$2.log"
    RUST_LOG=info nohup $PROBE "$1" "$2" > "$TMP/$2.log" 2>&1 &
    disown 2>/dev/null
    for _ in $(seq 1 100); do
        grep -q "^SERVING $2" "$TMP/$2.log" && return 0
        sleep 0.1
    done
    bad "the probe $1 $2 did not start"; cat "$TMP/$2.log"
    return 1
}

# run NAME ARGS...: one command; its status in RC, its output in $TMP/out and $TMP/err.
# `timeout`: a result that never arrives would hang, not fail.
run() {
    timeout 30 $SERVICE "${SVC_ARGS[@]}" cmd "$@" > "$TMP/out" 2> "$TMP/err" < /dev/null
    RC=$?
}

# expect WHAT STATUS [STDOUT]: the status, and stdout when given.
expect() {
    if [ "$RC" != "$2" ]; then
        bad "$1: exit $RC, want $2 ($(tr '\n' ' ' < "$TMP/err"))"
    elif [ $# -ge 3 ] && [ "$(cat "$TMP/out")" != "$3" ]; then
        bad "$1: stdout '$(cat "$TMP/out")', want '$3'"
    else
        ok "$1"
    fi
}

# said WHAT PATTERN: stderr has a line matching PATTERN.
said() {
    if grep -q -- "$2" "$TMP/err"; then ok "$1"; else
        bad "$1: stderr '$(tr '\n' ' ' < "$TMP/err")' has no '$2'"
    fi
}

serve serve p24.shell || exit 1

note "AC-24.12  arguments reach the handler as they were typed"
run p24.shell echo plain '' -a --help --allow-open --socket=x -- 'two words'
expect "everything after NAME is the service's" 0 "$(printf 'plain\n\n-a\n--help\n--allow-open\n--socket=x\n--\ntwo words')"

note "AC-24.3, AC-24.12  the exit status"
for n in 0 1 2 254; do
    run p24.shell exit "$n"
    expect "a handler's $n is the exit status" "$n"
done
run p24.shell exit 255
expect "255 is not a handler's status" 255
said "and stderr says which status it was" 'returned status 255'
run p24.shell exit -1
expect "a negative result exits 255" 255
said "with the status" 'returned status -1 '
run p24.shell fail
expect "a handler's Err exits 255" 255
said "with its name" 'returned status -2 (NameNotFound)'
run p24.absent echo
expect "a name that is not registered exits 255" 255
said "and says so" 'p24.absent: not registered'
# A pipe nobody reads: a write to it fails with EPIPE. The fifo is opened read-write first so
# that the write-only open does not wait for a reader.
mkfifo "$TMP/unread" && exec 8<>"$TMP/unread" 9>"$TMP/unread" 8<&-
timeout 30 $SERVICE "${SVC_ARGS[@]}" cmd p24.absent echo > /dev/null 2>&9 < /dev/null; RC=$?
expect "255 also when stderr cannot be written: a name that is not registered" 255
timeout 30 $SERVICE -d p24-no-such-device cmd p24.shell echo > /dev/null 2>&9 < /dev/null; RC=$?
expect "255 also when stderr cannot be written: no binder device" 255
exec 9>&-
run
expect "a line rsb_service refuses exits 2, as for its other commands" 2
said "with the usage" '^Usage: rsb_service cmd'

note "AC-24.7  the three descriptors"
printf 'typed\nlines\n' | timeout 30 $SERVICE "${SVC_ARGS[@]}" cmd p24.shell cat > "$TMP/out" 2> "$TMP/err"
RC=$?
expect "stdin reaches the handler and stdout comes back" 0 "$(printf 'typed\nlines')"
run p24.shell err 'to stderr'
expect "stderr is apart from stdout" 0 ""
said "and holds what the handler wrote" '^to stderr$'
# A reader of the pipe ends only once the service's copy of it is closed.
if out=$(timeout 30 $SERVICE "${SVC_ARGS[@]}" cmd p24.shell echo piped < /dev/null | cat) &&
    [ "$out" = piped ]; then
    ok "a pipe on stdout reads end-of-file when the command ends"
else
    bad "a pipe on stdout: got '$out'"
fi

note "AC-24.8  the caller opens the file the handler names"
FILE=$PWD/$TMP/opened.txt
run p24.shell write "$FILE" 'written by the service'
expect "write: opened, written" 0
if [ "$(cat "$FILE" 2>/dev/null)" = 'written by the service' ]; then
    ok "the file holds the handler's text"
else
    bad "the file holds '$(cat "$FILE" 2>&1)'"
fi
run p24.shell read "$FILE"
expect "read: the handler reads it back" 0 'written by the service'
run p24.shell read "$FILE.absent"
expect "a file that cannot be opened: the handler is refused" 3
said "the caller says why" "asked to open .*absent"

note "AC-24.15  a handler that panics"
run p24.shell panic
expect "the caller exits 255" 255
run p24.shell echo alive
expect "and the service takes the next command" 0 alive

note "AC-24.2  a service without a handler"
serve serve-none p24.none || exit 1
run p24.none anything
expect "exits 255" 255
said "the service's notice" '^No shell command implementation\.$'
said "and the status" 'returned status -38 (InvalidOperation)'

note "AC-24.9  a service that dies"
run p24.shell die
expect "inside its handler: 255" 255
said "the caller says it died" 'p24.shell died'
serve serve-mute p24.mute || exit 1
run p24.mute anything
expect "after the transaction, before a result: 255" 255
said "the caller says it died" 'p24.mute died'

note "AC-24.16  a service that answers and exits at once, $BYE_RUNS times"
lost=0
for i in $(seq 1 "$BYE_RUNS"); do
    serve serve "p24.bye$i" || exit 1
    run "p24.bye$i" bye 5
    if [ "$RC" != 5 ] || [ -s "$TMP/err" ]; then
        lost=$((lost + 1))
        printf '    run %s: exit %s, %s\n' "$i" "$RC" "$(tr '\n' ' ' < "$TMP/err")"
    fi
done
if [ "$lost" = 0 ]; then
    ok "every run returned the result, none reported a death"
else
    bad "$lost of $BYE_RUNS runs lost the result"
fi

printf '\n==== Plan 24 shell command (kernel): %d passed, %d failed ====\n' "$PASS" "$FAIL"
[ "$FAIL" -eq 0 ]
