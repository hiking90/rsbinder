#!/usr/bin/env bash
# Plan 21: the suites that need a binder driver, on a user-space broker.
#
# Runs `rsb_hub --socket`, the test service and the tests where no binder
# device exists, so every `ProcessState::init_default()` in them takes the
# broker's socket: the rule that picks the socket is under test with them.
# The library reads no environment variable for this, so the machine itself
# has to look that way.
#
#   ./scripts/run_broker_suite.sh
#
# On Linux the script re-executes itself in a user and mount namespace of its
# own (`unshare -Urm`, so unprivileged user namespaces are needed) and mounts
# an empty tmpfs over /dev/binderfs and over /run, where the default socket
# path is. In that namespace `/` belongs to an unmapped uid, which the hub's
# configuration loader refuses, so the hub runs with --insecure-allow-all:
# its policy is not what the Linux run checks.
#
# On a system without a binder driver (FreeBSD) there is nothing to hide: the
# hub runs as the invoking user with tests/policy/permissive.toml, and
# /var/run/rsbinder has to be writable by that user.
#
# What is left out, and why, is in EXCLUDED below. A test that is added there
# is a test the broker does not pass: the list is the whole difference from
# the kernel run.
set -u

cd "$(dirname "$0")/.." || exit 1

LOG_DIR=${LOG_DIR:-target/broker-suite}
# The broker's I/O threads (`rsb_hub --socket-threads`): BROKER_THREADS=4 runs everything on four.
SOCKET=(--socket --socket-mode 0666 --socket-threads "${BROKER_THREADS:-1}")
SKIP=(--skip test_vintf_parcelable_holder_cannot_contain_unstable_parcelable
      --skip test_vintf_parcelable_holder_cannot_contain_not_vintf_parcelable
      --skip test_versioned_unknown_union_field_triggers_error)
# rsbinder's unit tests that name a binderfs path themselves; `--exact`, or a name is a prefix.
EXCLUDED=(--exact --skip binderfs::tests::test_add_device --skip tests::process_state)
# The tests of tests/tests/freeze_kernel.rs that call `supported_or_refused`.
FREEZE_REFUSALS=3
# Not run at all: tests/tests/reconnect_hub_restart.rs restarts the hub, and
# on this path the hub is the broker, so every connection ends with it.

LINUX=false
[ "$(uname -s)" = Linux ] && LINUX=true

if [ "${1:-}" != --inside ]; then
    cargo build -p rsbinder-tools --features broker --bins || exit 1
    cargo test -p tests --features broker,rpc --no-run || exit 1
    cargo build -p tests --features broker,rpc --bins || exit 1
    cargo test -p rsbinder --features broker --lib --no-run || exit 1
    cargo test -p rsbinder-topic --features rsbinder/broker --no-run || exit 1
    mkdir -p "$LOG_DIR"
    if $LINUX; then
        exec unshare -Urm "$0" --inside
    fi
fi

if $LINUX; then
    if [ -e /dev/binderfs ]; then
        mount -t tmpfs none /dev/binderfs || exit 1
    fi
    mount -t tmpfs none /run || exit 1
    HUB_ACCESS=(--insecure-allow-all)
else
    # No driver to hide. The hub is this user's, so its policy file is read as on a device.
    if ! mkdir -p /var/run/rsbinder 2>/dev/null || [ ! -w /var/run/rsbinder ]; then
        echo "run_broker_suite: /var/run/rsbinder is not writable; as root:"
        echo "    install -d -o $(id -un) /var/run/rsbinder"
        exit 1
    fi
    HUB_ACCESS=(--config tests/policy/permissive.toml)
fi
if [ -e /dev/binderfs/binder ] || [ -e /dev/binder ]; then
    echo "run_broker_suite: a binder device is still visible"
    exit 1
fi

HUB_PID=
SVC_PID=
PASS=0
FAIL=0
FAILED=()

stop() {
    [ -n "$SVC_PID" ] && kill "$SVC_PID" 2>/dev/null && wait "$SVC_PID" 2>/dev/null
    [ -n "$HUB_PID" ] && kill "$HUB_PID" 2>/dev/null && wait "$HUB_PID" 2>/dev/null
}
trap stop EXIT

start_service() {
    [ -n "$SVC_PID" ] && kill "$SVC_PID" 2>/dev/null && wait "$SVC_PID" 2>/dev/null
    RUST_LOG=info "target/debug/$1" > "$LOG_DIR/$1.log" 2>&1 &
    SVC_PID=$!
    echo "$SVC_PID" > "$LOG_DIR/test_service.pid"
    bash scripts/ci_wait_test_service_ready.sh "$LOG_DIR/$1.log" "$LOG_DIR/test_service.pid"
}

# step NAME cargo-test-args...
# libtest exits 0 when a `cfg` leaves a file with nothing to run: a step has to pass a test.
step() {
    local name=$1 log passed
    shift
    log="$LOG_DIR/$(tr -c 'a-zA-Z0-9\n' '_' <<<"$name").log"
    cargo test "$@" > "$log" 2>&1
    local rc=$?
    passed=$(awk '/^test result: ok/ { n += $4 } END { print n + 0 }' "$log")
    if [ $rc -eq 0 ] && [ "$passed" -gt 0 ] && ! grep -q 'test result: FAILED' "$log"; then
        PASS=$((PASS + 1))
        printf '  PASS  %s (%s tests)\n' "$name" "$passed"
    else
        FAIL=$((FAIL + 1))
        FAILED+=("$name")
        printf '  FAIL  %s — %s\n' "$name" "$log"
        grep -E 'panicked at|^test .* FAILED|^error' "$log" | head -20
    fi
}

RUST_LOG=info target/debug/rsb_hub "${SOCKET[@]}" "${HUB_ACCESS[@]}" \
    > "$LOG_DIR/rsb_hub.log" 2>&1 &
HUB_PID=$!
bash scripts/ci_wait_hub_ready.sh "$LOG_DIR/rsb_hub.log" "$HUB_PID" || exit 1
start_service test_service || exit 1

T=(-p tests --features broker,rpc)
step "tests (sync service)" "${T[@]}" -- "${SKIP[@]}"
DRIVER_TESTS=(death_reorder_kernel lazy_descriptor_kernel local_async_kernel reconnect_kernel
              mesh_kernel gateway_kernel fmq_binder)
for t in "${DRIVER_TESTS[@]}"; do
    step "tests: $t" "${T[@]}" --test "$t" -- --ignored --test-threads=1
done
# Linux alone: it reads binderfs's feature files. A broker has no freeze notifications, so the
# tests that need them check the refusal and say so; how many do is fixed, so that a test which
# starts to skip more does not pass unseen.
if $LINUX; then
    step "tests: freeze_kernel" "${T[@]}" --test freeze_kernel -- --ignored --test-threads=1 \
        --nocapture
    refusals=$(grep -c 'checked the refusal only' "$LOG_DIR/tests__freeze_kernel.log")
    if [ "$refusals" -ne "$FREEZE_REFUSALS" ]; then
        FAIL=$((FAIL + 1))
        FAILED+=("freeze_kernel refusals")
        printf '  FAIL  freeze_kernel: %s tests checked the refusal only, expected %s\n' \
            "$refusals" "$FREEZE_REFUSALS"
    fi
fi
step "tests: async_wait + entry_kernel_options" "${T[@]}" --test async_wait \
    --test entry_kernel_options -- --ignored --test-threads=1
step "rsbinder lib" -p rsbinder --features broker --lib -- "${EXCLUDED[@]}"
step "rsbinder-topic two_process" -p rsbinder-topic --features rsbinder/broker \
    --test two_process -- --ignored --test-threads=1
step "rsbinder-topic registry" -p rsbinder-topic --features rsbinder/broker \
    --test registry -- --ignored --test-threads=1
# The plan 15 fleet; `hub_restarts` restarts the hub, which is the broker here (see above).
FLEET_SECS=${FLEET_SECS:-20} step "tests: topic_fleet" "${T[@]}" --test topic_fleet -- \
    --ignored --test-threads=1 --skip hub_restarts
start_service test_service_async || exit 1
step "tests (async service)" "${T[@]}" -- "${SKIP[@]}"

# The AC scripts whose hub runs without a policy file, each with its own hub on the socket. The
# others start theirs with --config, which the namespace's unmapped owner of `/` rules out.
if $LINUX; then
    stop
    SVC_PID=
    HUB_PID=
    for ac in pipe cancel observer work_source mmap_size stream shell_cmd access; do
        log="$LOG_DIR/ac_$ac.log"
        if RSB_HUB_ARGS="${SOCKET[*]}" bash "tests/scripts/run_${ac}_ac.sh" \
            > "$log" 2>&1 && ! grep -q '^  FAIL' "$log"; then
            PASS=$((PASS + 1))
            printf '  PASS  run_%s_ac.sh (%s checks)\n' "$ac" "$(grep -c 'PASS' "$log")"
        else
            FAIL=$((FAIL + 1))
            FAILED+=("run_${ac}_ac.sh")
            printf '  FAIL  run_%s_ac.sh — %s\n' "$ac" "$log"
            grep -E 'FAIL|panicked' "$log" | head -10
        fi
    done
fi

# The topic AC scripts start each hub with --config: on a system without a driver alone, where
# they find no device and use the socket themselves (tests/scripts/portable.sh).
if ! $LINUX; then
    stop
    SVC_PID=
    HUB_PID=
    for ac in topic_registry topic_tool shell_cmd access; do
        log="$LOG_DIR/ac_$ac.log"
        # The hub of these two has no policy file and takes the socket as it does on Linux.
        hub_args=
        case "$ac" in shell_cmd|access) hub_args="${SOCKET[*]}" ;; esac
        if RSB_HUB_ARGS="$hub_args" bash "tests/scripts/run_${ac}_ac.sh" > "$log" 2>&1 &&
            ! grep -q '^  FAIL' "$log"; then
            PASS=$((PASS + 1))
            printf '  PASS  run_%s_ac.sh (%s checks)\n' "$ac" "$(grep -c '^  PASS' "$log")"
        else
            FAIL=$((FAIL + 1))
            FAILED+=("run_${ac}_ac.sh")
            printf '  FAIL  run_%s_ac.sh — %s\n' "$ac" "$log"
            grep -E 'FAIL|panicked' "$log" | head -10
        fi
    done
fi

printf '\nbroker suite: %d passed, %d failed\n' "$PASS" "$FAIL"
[ "$FAIL" -eq 0 ] || { printf '  failed: %s\n' "${FAILED[@]}"; exit 1; }
