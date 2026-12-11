#!/usr/bin/env bash
# Plan 21: callers at once, on the kernel driver and on a user-space broker.
#
#   bench/ipc-compare/broker.sh [repeats]
#   SET=pubsub bench/ipc-compare/broker.sh [repeats]
#
# B7 (N callers of one server, 64 bytes, round trips) for N in 1 2 4 8 16, first against the
# kernel binder device, then against `rsb_hub --socket` in a user and mount namespace where no
# device is visible, as scripts/run_broker_suite.sh makes one. The same binaries run both: the
# library picks the device when there is one and the socket when there is none.
#
# SET=pubsub is B3 on the two paths in place of B7: one publisher at 10 kHz to 1 and 8
# subscribers, 64 B, 64 KiB and 1 MiB, through rsbinder-topic's ring (blocking and polling),
# its loans (read in place and copied out) and oneway calls. A topic's records go through
# shared memory, which the broker only hands over; a oneway call goes through the broker each
# time. Its rows have no CPU share beside them, and its results go to <time>-broker-pubsub/.
#
# Beside each broker row goes how much of one CPU the broker's thread used while the row ran,
# user and system, read from /proc: the broker is one thread, so near 100% it is what bounds
# the row. The hub's binder thread is reported the same way on both paths (the server is found
# through it once per caller, not per call).
#
# The server's threads and the broker are placed by the scheduler (`--server-pin no`); callers
# are pinned as run.sh pins them. Everything is a release build. Starts and stops its own hubs:
# run it with no rsb_hub up, every CPU on the `performance` governor (ALLOW_GOVERNOR=1 measures
# anyway and records it), and nothing else running.
#
# Results: plans/21-broker-bench/<time>-broker/ (conditions.txt, results-<repeat>.csv with the
# rows of both paths, cpu-<repeat>.txt).
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
bin=$here/target/release/ipc-compare
hub=$root/target/release/rsb_hub
callers=${CALLERS:-1 2 4 8 16}
# Calls of each caller. A thread's CPU time comes in ticks of 10 ms: this many calls take
# seconds on either path, so a share is known to a percent or two.
count=${COUNT:-100000}

# The broker's I/O threads (`rsb_hub --socket-threads`). The share printed is the sum over
# them: N threads can reach N times 100%.
threads=${BROKER_THREADS:-1}
# The bytes of each call and its reply, and how many threads of another process have used
# binder once and sleep (IDLE: on a broker, connections it waits on beside the callers').
size=${SIZE:-64}
idle=${IDLE:-0}
# `calls` (B7) or `pubsub` (B3).
set_name=${SET:-calls}
case "$set_name" in
    calls|pubsub) ;;
    *) echo "broker.sh: unknown SET $set_name (calls, pubsub)" >&2; exit 2 ;;
esac

# thread_ticks PID NAME: user and system ticks of the threads called NAME, summed.
thread_ticks() {
    local t user=0 system=0 u s
    for t in /proc/"$1"/task/*; do
        if [ "$(cat "$t/comm" 2>/dev/null)" = "$2" ]; then
            # Fields 14 and 15, after a comm that may hold spaces.
            read -r u s <<< "$(sed 's/^.*) //' "$t/stat" | awk '{ print $12, $13 }')"
            user=$((user + u)) system=$((system + s))
        fi
    done
    echo "$user $system"
}

# pubsub_rows PATH CSV: the B3 rows of one path. The path goes after the row's impl.
pubsub_rows() {
    local path=$1 csv=$2 n size wait touch
    b3() {
        "$bin" b3 "$@" --n "$n" --size "$size" --rate 10000 \
            | sed "s/^\(b3,[^,]*\),/\1-$path,/" | tee -a "$csv"
    }
    for n in 1 8; do
        for size in 64 65536 1048576; do
            for wait in block poll; do b3 --impl rsb-topic --wait "$wait"; done
            # A oneway call's payload is in the transaction, whose buffer ends below 1 MiB.
            if [ "$size" -lt 1048576 ]; then b3 --impl rsb-oneway --wait block; fi
            if [ "$size" -ge 65536 ]; then
                for touch in no yes; do
                    b3 --impl rsb-topic-loan --wait block --touch "$touch"
                done
            fi
        done
    done
}

# rows PATH HUB_PID CSV CPU: the B7 rows of one path, and the hub's threads beside each.
rows() {
    local path=$1 hub_pid=$2 csv=$3 cpu=$4 n hz
    if [ "$set_name" = pubsub ]; then
        pubsub_rows "$path" "$csv"
        return
    fi
    hz=$(getconf CLK_TCK)
    for n in $callers; do
        local b0 m0 b1 m1 line
        read -r -a b0 <<< "$(thread_ticks "$hub_pid" rsb_hub:broker)"
        read -r -a m0 <<< "$(thread_ticks "$hub_pid" rsb_hub)"
        line=$("$bin" b7 --impl rsb --n "$n" --size "$size" --idle "$idle" --server-pin no \
            --count "$count")
        read -r -a b1 <<< "$(thread_ticks "$hub_pid" rsb_hub:broker)"
        read -r -a m1 <<< "$(thread_ticks "$hub_pid" rsb_hub)"
        # The path goes where the row has its impl: `rsb` is both otherwise.
        echo "${line/,rsb,/,rsb-$path,}" | tee -a "$csv"
        # The share is of the time the calls took, which the row gives: its callers wait two
        # seconds and more to start together, and the threads are idle then.
        echo "$line" | awk -F, -v path="$path" -v hz="$hz" \
            -v bu=$((b1[0] - b0[0])) -v bs=$((b1[1] - b0[1])) \
            -v mu=$((m1[0] - m0[0])) -v ms=$((m1[1] - m0[1])) '{
                if ($14 <= 0) { printf "%s n=%d: no calls\n", path, $4; next }
                w = $4 * ($7 + $8) / $14
                printf "%s n=%d calls took %.2fs; broker thread: user %.0f%% sys %.0f%%; " \
                    "hub binder thread: user %.0f%% sys %.0f%%\n", path, $4, w,
                    100 * bu / hz / w, 100 * bs / hz / w, 100 * mu / hz / w, 100 * ms / hz / w
            }' | tee -a "$cpu"
    done
}

if [ "${1:-}" = --inside ]; then
    # In the namespace: no device, a hub on the default socket, the rows of the broker path.
    csv=$2 cpu=$3
    if [ -e /dev/binderfs ]; then mount -t tmpfs none /dev/binderfs; fi
    mount -t tmpfs none /run
    "$hub" --socket --socket-mode 0666 --socket-threads "$threads" --insecure-allow-all \
        > /dev/null 2>&1 &
    hub_pid=$!
    trap 'kill "$hub_pid" 2>/dev/null || true' EXIT
    for _ in $(seq 1 50); do [ -S /var/run/rsbinder/broker ] && break; sleep 0.1; done
    rows broker "$hub_pid" "$csv" "$cpu"
    exit 0
fi

repeats=${1:-1}
if pgrep -x rsb_hub > /dev/null; then
    echo "broker.sh: an rsb_hub is running; stop it, this script starts its own" >&2
    exit 1
fi
governors=$(cat /sys/devices/system/cpu/cpu*/cpufreq/scaling_governor | sort -u | tr '\n' ' ')
if [ "$governors" != "performance " ] && [ "${ALLOW_GOVERNOR:-0}" != 1 ]; then
    echo "broker.sh: governor is '$governors', not performance; ALLOW_GOVERNOR=1 measures anyway" >&2
    exit 1
fi

(cd "$root" && cargo build --release --quiet -p rsbinder-tools --features broker --bin rsb_hub)
(cd "$here" && cargo build --release --quiet --features broker)

suffix=broker
if [ "$set_name" = pubsub ]; then suffix=broker-pubsub; fi
out=$root/plans/21-broker-bench/$(date +%Y%m%d-%H%M%S)-$suffix
mkdir -p "$out"
{
    echo "date: $(date -Is)"
    if [ "$set_name" = pubsub ]; then
        echo "set: broker-pubsub, repeats: $repeats, broker I/O threads: $threads"
    else
        echo "set: broker, repeats: $repeats, callers: $callers, broker I/O threads: $threads"
    fi
    echo "git: $(git -C "$root" rev-parse --short HEAD) on $(git -C "$root" branch --show-current)," \
        "$(git -C "$root" status --short | wc -l) changed paths"
    echo "kernel: $(uname -r)"
    echo "binder driver: $([ -d /sys/module/rust_binder ] && echo rust_binder || echo C binder)"
    echo "cpu: $(lscpu | sed -n 's/^Model name: *//p'), $(nproc) cpus"
    echo "governor: $governors"
    if [ "$set_name" = pubsub ]; then
        echo "pinning: publisher cpu 1; subscribers cpus 2,3,4,5,6,7,0,8 in that order; the hub" \
            "and the broker are not pinned"
    else
        echo "pinning: callers on cpus 2,3,4,5,6,7,0,8 in that order; the server, the hub and" \
            "the broker are not pinned"
    fi
    echo "rustc: $(rustc -V)"
    echo "loadavg: $(cat /proc/loadavg)"
} > "$out/conditions.txt"
cat "$out/conditions.txt"

for r in $(seq 1 "$repeats"); do
    csv=$out/results-$r.csv
    cpu=$out/cpu-$r.txt
    "$bin" header > "$csv"

    # SKIP_KERNEL=1: the broker's rows alone, to compare its own settings.
    if [ "${SKIP_KERNEL:-0}" != 1 ]; then
        "$hub" --insecure-allow-all > /dev/null 2>&1 &
        hub_pid=$!
        sleep 1
        kill -0 "$hub_pid" 2>/dev/null || { echo "broker.sh: the kernel-path hub did not start" >&2; exit 1; }
        rows kernel "$hub_pid" "$csv" "$cpu"
        kill "$hub_pid"
        wait "$hub_pid" 2>/dev/null || true
    fi

    unshare -Urm "$0" --inside "$csv" "$cpu"
done
echo "results: $out"
