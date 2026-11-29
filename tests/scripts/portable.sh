# Sourced by the topic AC scripts: what GNU and FreeBSD userlands spell differently, and the
# broker in place of a binder device (plan 22).

# file_id FILE: inode and change time, which cargo's uplift changes (it replaces the file).
file_id() {
    if stat -c '%i %z' / >/dev/null 2>&1; then
        stat -c '%i %z' "$1" 2>/dev/null
    else
        stat -f '%i %c' "$1" 2>/dev/null
    fi
}

# now_ms: the wall clock in milliseconds (bash's EPOCHREALTIME; `date +%N` is GNU's alone).
now_ms() {
    local t=${EPOCHREALTIME/[.,]/}
    echo $((t / 1000))
}

# all_stopped PID: every thread of PID is stopped (SIGSTOP has reached each).
all_stopped() {
    if [ -d /proc/"$1"/task ]; then
        ! awk '{sub(/.*\) /, ""); if ($1 != "T") f=1} END {exit !f}' /proc/"$1"/task/*/stat \
            2>/dev/null
    else
        # FreeBSD: a line per thread; `T` leads the state of a stopped one.
        local states
        states=$(ps -H -o state= -p "$1" 2>/dev/null) || return 1
        [ -n "$states" ] && ! printf '%s\n' "$states" | grep -qv '^ *T'
    fi
}

# Without a binder device the hub serves on the broker's socket (rsbinder-tools feature
# `broker`), the clients are built to reach it, and rsb_service is told to.
if [ -e /dev/binderfs/binder ] || [ -e /dev/binder ]; then
    BROKER_FEATURE=
    HUB_SOCKET=()
    SVC_SOCKET=()
else
    BROKER_FEATURE=broker
    HUB_SOCKET=(--socket)
    SVC_SOCKET=(--socket)
fi
# features LIST...: a --features argument of LIST and, on the broker, `broker`.
features() {
    local all
    all=$(printf '%s,' "$@" "$BROKER_FEATURE")
    all=${all%,}
    all=${all#,}
    all=${all//,,/,}
    [ -n "$all" ] && printf '%s\n' --features "$all"
}
