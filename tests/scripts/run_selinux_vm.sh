#!/usr/bin/env bash
# Plan 6-6: rsb_hub on a kernel with SELinux, which this host does not run. A guest boots this
# host's kernel twice, with SELinux on its command line and without, and in each runs rsb_hub
# on kernel binder and asks it with `rsb` (tests/scripts/selinux_vm_guest.sh):
#
#   - with SELinux, the context manager asks the driver for its callers' contexts
#     (`rsbinder::selinux_available`); transactions to it must still succeed, the context must
#     arrive, and `checkServiceAccess` must refuse an empty sidName;
#   - without, no context arrives and an empty sidName is accepted.
#
#   ./tests/scripts/run_selinux_vm.sh
#   ./tests/scripts/run_selinux_vm.sh --check    # exit 77 and say what is missing, or exit 0
#
# No policy is loaded in the guest: SELinux is enabled and permissive, and every task has the
# kernel's initial context. What a loaded policy changes is not shown here.
#
# Not named run_*_ac.sh: the gate's kernel tier runs those by glob, without asking --check
# first. The guest is run_vsock_vm.sh's: this host's kernel, its root read-only over 9p, so
# the binaries run there as built here. Needs qemu-system-x86_64, /dev/kvm, mkinitcpio (Arch),
# a /boot/vmlinuz-* of the running kernel (or SELINUX_VM_KERNEL) built with SELinux, and binder
# in that kernel. No root on the host: the guest's root creates the binder device.
set -u

cd "$(dirname "$0")/../.." || exit 1
REPO=$PWD
WORK=$REPO/target/selinux-vm
KVER=$(uname -r)
PASS=0; FAIL=0
QEMU_PID=

note() { printf '\n=== %s\n' "$*"; }
need() { echo "$*"; exit 77; }

kernel=${SELINUX_VM_KERNEL:-}
if [ -z "$kernel" ]; then
    for k in /boot/vmlinuz-*; do
        if [ -r "$k" ] && file -L "$k" | grep -qF "version $KVER"; then kernel=$k; fi
    done
fi
[ -n "$kernel" ] || need "no readable /boot/vmlinuz-* of $KVER; set SELINUX_VM_KERNEL"
command -v qemu-system-x86_64 >/dev/null || need "qemu-system-x86_64"
command -v mkinitcpio >/dev/null || need "mkinitcpio"
[ -w /dev/kvm ] || need "write access to /dev/kvm"
if [ -r /proc/config.gz ]; then
    zcat /proc/config.gz | grep -qx 'CONFIG_SECURITY_SELINUX=y' ||
        need "a kernel built with CONFIG_SECURITY_SELINUX=y"
fi
[ "${1:-}" = --check ] && exit 0

cleanup() { [ -n "$QEMU_PID" ] && kill -KILL "$QEMU_PID" 2>/dev/null; }
trap cleanup EXIT

note "build"
cargo build -p rsbinder-tools --bin rsb_hub --bin rsb --bin rsb_device || exit 1
BIN=$REPO/target/debug

mkdir -p "$WORK"
cat >"$WORK/mkinitcpio.conf" <<EOF
MODULES=(9pnet_virtio 9p)
BINARIES=()
FILES=($REPO/tests/scripts/vsock_vm_init.sh)
HOOKS=(base)
COMPRESSION=cat
EOF
mkinitcpio -c "$WORK/mkinitcpio.conf" -k "$KVER" -g "$WORK/initramfs.img" >"$WORK/mkinitcpio.log" 2>&1 ||
    { cat "$WORK/mkinitcpio.log"; exit 1; }
echo "kernel $kernel"

# The LSMs this kernel was built to start, with selinux added: `lsm=` replaces the list.
built_lsm=$(zcat /proc/config.gz 2>/dev/null | sed -n 's/^CONFIG_LSM="\(.*\)"$/\1/p')
WITH_SELINUX="lsm=${built_lsm:+$built_lsm,}selinux selinux=1 enforcing=0"

# boot NAME SELINUX KERNEL_ARGS...: the guest's console in $WORK/NAME.log.
boot() {
    local name=$1 selinux=$2 log=$WORK/$1.log line
    shift 2
    note "$name"
    timeout -s KILL 180 qemu-system-x86_64 -enable-kvm -cpu host -m 2G -smp 2 \
        -nographic -monitor none -no-reboot \
        -kernel "$kernel" -initrd "$WORK/initramfs.img" \
        -virtfs local,path=/,mount_tag=hostroot,security_model=none,readonly=on \
        -append "console=ttyS0 quiet panic=-1 rdinit=$REPO/tests/scripts/vsock_vm_init.sh rsbvm_dir=$REPO/tests/scripts rsbvm_guest=selinux_vm_guest.sh rsbvm_repo=$REPO rsbvm_bin=$BIN rsbvm_selinux=$selinux $*" \
        </dev/null >"$log" 2>&1 &
    QEMU_PID=$!
    wait "$QEMU_PID"; QEMU_PID=
    tr -d '\r' <"$log" | grep -E '^GUEST(-PASS|-FAIL|:)' | sed 's/^GUEST-PASS/  PASS /; s/^GUEST-FAIL/  FAIL /; s/^GUEST:/  note /'
    PASS=$((PASS + $(tr -d '\r' <"$log" | grep -c '^GUEST-PASS')))
    FAIL=$((FAIL + $(tr -d '\r' <"$log" | grep -c '^GUEST-FAIL')))
    line=$(tr -d '\r' <"$log" | grep -oE 'GUEST-EXIT=[0-9]+' | tail -n 1)
    if [ "${line#GUEST-EXIT=}" != 0 ]; then
        FAIL=$((FAIL + 1))
        printf '  FAIL  %s: the guest ended with %s (%s)\n' "$name" "${line:-no status}" "$log"
    fi
}

boot selinux 1 "$WITH_SELINUX"
boot plain 0

printf '\n==== Plan 6-6 rsb_hub with and without SELinux: %d passed, %d failed ====\n' "$PASS" "$FAIL"
[ "$FAIL" -eq 0 ] && [ "$PASS" -gt 0 ]
