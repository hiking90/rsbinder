#!/usr/bin/bash
# Runs inside the guest of run_selinux_vm.sh, as PID 1 and root on the host's read-only root.
# rsbvm_selinux says what the boot was asked for: 1 with SELinux on the kernel command line,
# 0 without. Lines `GUEST-PASS`/`GUEST-FAIL` and GUEST-EXIT=<failures> are what the host reads.
FAILS=0
ok()  { echo "GUEST-PASS $*"; }
bad() { echo "GUEST-FAIL $*"; FAILS=$((FAILS+1)); }
finish() {
    echo "GUEST-EXIT=$1"
    sync
    echo o >/proc/sysrq-trigger
    sleep 10
}

cd "$rsbvm_repo" || finish 123
HUB=$rsbvm_bin/rsb_hub
RSB=$rsbvm_bin/rsb
DEVICE=$rsbvm_bin/rsb_device
LOG=/tmp/hub.log
OUT=/tmp/out

echo "GUEST: lsm=$(cat /sys/kernel/security/lsm 2>/dev/null)"
if [ "$rsbvm_selinux" = 1 ]; then
    # What `rsbinder::selinux_available` looks for; a distribution's init mounts it.
    mount -t selinuxfs selinuxfs /sys/fs/selinux || finish 122
    [ -e /sys/fs/selinux/enforce ] && ok "selinuxfs is mounted (enforce=$(cat /sys/fs/selinux/enforce))" \
        || bad "no /sys/fs/selinux/enforce"
    echo "GUEST: this process's context: $(tr -d '\0' </proc/self/attr/current)"
else
    [ -e /sys/fs/selinux/enforce ] && bad "selinuxfs present in the boot without SELinux" \
        || ok "no selinuxfs"
fi

"$DEVICE" binder || finish 121
RUST_LOG=debug "$HUB" --insecure-allow-all >"$LOG" 2>&1 &
for _ in $(seq 1 50); do
    "$RSB" check manager >/dev/null 2>&1 && break
    sleep 0.1
done

# ask WANT_RC WHAT ARGS...
ask() {
    local want=$1 what=$2 rc
    shift 2
    "$RSB" "$@" >"$OUT" 2>&1
    rc=$?
    if [ "$rc" = "$want" ]; then ok "$what"; else
        bad "$what (exit $rc, want $want: $(head -3 "$OUT" | tr '\n' '|'))"
    fi
}

# G1: with TXN_SECURITY_CTX on the context manager, a transaction to it still succeeds.
ask 0 "a transaction to the context manager succeeds" check manager
ask 0 "and one that lists" list

if [ "$rsbvm_selinux" = 1 ]; then
    ask 2 "an empty sidName is refused where the host has SELinux" access 0 find rsb66.any
    grep -q "incomplete arguments" "$OUT" && ok "as incomplete arguments" || bad "message: $(head -2 "$OUT")"
    ask 0 "a sidName is accepted, the uid judged" access --sid u:r:any:s0 0 find rsb66.any
    ask 1 "and a uid with no mapping is denied" access --sid u:r:any:s0 4294967295 find rsb66.any
    # G2: the hub received its caller's context from the driver.
    if grep -q 'checkServiceAccess from Some(Kernel {.*sid: Some(' "$LOG"; then
        ok "the hub received the caller's context: $(grep -o 'sid: Some([^)]*)' "$LOG" | sort -u | head -3 | tr '\n' ' ')"
    else
        bad "no caller context reached the hub: $(grep 'checkServiceAccess from' "$LOG" | head -2)"
    fi
else
    ask 0 "an empty sidName is accepted where the host has no SELinux" access 0 find rsb66.any
    if grep -q 'checkServiceAccess from Some(Kernel {.*sid: None' "$LOG"; then
        ok "and no context reaches the hub"
    else
        bad "unexpected caller: $(grep 'checkServiceAccess from' "$LOG" | head -2)"
    fi
fi

if [ "$FAILS" -ne 0 ]; then
    echo "GUEST: hub log tail:"; tail -15 "$LOG"
    echo "GUEST: dmesg tail:"; dmesg | tail -15
fi
finish "$FAILS"
