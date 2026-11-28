#!/usr/bin/env bash
# Plan 21: the suites that need a binder driver, on a user-space broker.
#
# Runs `rsb_hub --socket`, the test service and the tests where no binder
# device exists, so every `ProcessState::init_default()` in them takes the
# broker's socket: the rule that picks the socket is under test with them.
# The library reads no environment variable for this, so the machine itself
# has to look that way. The script re-executes itself in a user and mount
# namespace of its own (`unshare -Urm`) and mounts an empty tmpfs over
# /dev/binderfs and over /run, where the default socket path is.
#
#   ./scripts/run_broker_suite.sh
#
# Linux only, with unprivileged user namespaces. In that namespace `/` belongs
# to an unmapped uid, which the hub's configuration loader refuses, so the hub
# runs with --insecure-allow-all: its policy is not what this run checks.
#
# What is left out, and why, is in EXCLUDED below. A test that is added there
# is a test the broker does not pass: the list is the whole difference from
# the kernel run.
set -u

cd "$(dirname "$0")/.." || exit 1

LOG_DIR=${LOG_DIR:-target/broker-suite}
SKIP=(--skip test_vintf_parcelable_holder_cannot_contain_unstable_parcelable
      --skip test_vintf_parcelable_holder_cannot_contain_not_vintf_parcelable
      --skip test_versioned_unknown_union_field_triggers_error)
# rsbinder's unit tests that name a binderfs path themselves.
EXCLUDED=(--skip binderfs::tests::test_add_device --skip tests::process_state)
# Not run at all: tests/tests/reconnect_hub_restart.rs restarts the hub, and
# on this path the hub is the broker, so every connection ends with it.

if [ "${1:-}" != --inside ]; then
    [ "$(uname -s)" = Linux ] || { echo "run_broker_suite: Linux only"; exit 1; }
    cargo build -p rsbinder-tools --features broker --bins || exit 1
    cargo test -p tests --features broker,rpc --no-run || exit 1
    cargo test -p rsbinder --features broker --lib --no-run || exit 1
    cargo test -p rsbinder-topic --features rsbinder/broker --no-run || exit 1
    mkdir -p "$LOG_DIR"
    exec unshare -Urm "$0" --inside
fi

if [ -e /dev/binderfs ]; then
    mount -t tmpfs none /dev/binderfs || exit 1
fi
mount -t tmpfs none /run || exit 1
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
step() {
    local name=$1 log
    shift
    log="$LOG_DIR/$(tr -c 'a-zA-Z0-9\n' '_' <<<"$name").log"
    if cargo test "$@" > "$log" 2>&1 && ! grep -q 'test result: FAILED' "$log"; then
        PASS=$((PASS + 1))
        printf '  PASS  %s (%s)\n' "$name" "$(grep -c '^test result: ok' "$log") binaries"
    else
        FAIL=$((FAIL + 1))
        FAILED+=("$name")
        printf '  FAIL  %s — %s\n' "$name" "$log"
        grep -E 'panicked at|^test .* FAILED|^error' "$log" | head -20
    fi
}

RUST_LOG=info target/debug/rsb_hub --socket --socket-mode 0666 --insecure-allow-all \
    > "$LOG_DIR/rsb_hub.log" 2>&1 &
HUB_PID=$!
bash scripts/ci_wait_hub_ready.sh "$LOG_DIR/rsb_hub.log" "$HUB_PID" || exit 1
start_service test_service || exit 1

T=(-p tests --features broker,rpc)
step "tests (sync service)" "${T[@]}" -- "${SKIP[@]}"
for t in death_reorder_kernel freeze_kernel lazy_descriptor_kernel local_async_kernel \
         reconnect_kernel fmq_binder mesh_kernel gateway_kernel; do
    step "tests: $t" "${T[@]}" --test "$t" -- --ignored --test-threads=1
done
step "tests: async_wait + entry_kernel_options" "${T[@]}" --test async_wait \
    --test entry_kernel_options -- --ignored --test-threads=1
step "rsbinder lib" -p rsbinder --features broker --lib -- "${EXCLUDED[@]}"
step "rsbinder-topic two_process" -p rsbinder-topic --features rsbinder/broker \
    --test two_process -- --ignored --test-threads=1
step "rsbinder-topic registry" -p rsbinder-topic --features rsbinder/broker \
    --test registry -- --ignored --test-threads=1
start_service test_service_async || exit 1
step "tests (async service)" "${T[@]}" -- "${SKIP[@]}"

printf '\nbroker suite: %d passed, %d failed\n' "$PASS" "$FAIL"
[ "$FAIL" -eq 0 ] || { printf '  failed: %s\n' "${FAILED[@]}"; exit 1; }
