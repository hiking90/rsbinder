// Copyright 2026 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Shared-memory primitives: the pieces a queue is built from, usable on
//! their own.
//!
//! **Provisional** (`book/src/stability-tiers.md`, "Shared-memory
//! primitives"): the module wraps system calls and has no wire or layout of
//! its own, so the tier covers the Rust signatures only.
//!
//! [`MessageQueue`](crate::MessageQueue) is one protocol over memory two
//! processes map. This module is what lies under it, without the protocol:
//!
//! | Need | Item |
//! |---|---|
//! | Make the memory | [`create`] (a memfd), [`add_seals`], [`seal_unsupported`], [`seals`], [`Seals`], [`KERNEL_SEALS`] |
//! | Hand it to a peer that may only read it, and tell such an fd | [`share_read_only`], [`write_refused`] |
//! | Map it | [`Mapping`], [`RoMapping`], and [`Mapping::heap`] for tests |
//! | Split it by its layout | [`Carve`], [`RoCarve`] |
//! | Load and store a word, an array of words | [`Word`], [`Words`] |
//! | Copy bytes in and out without a data race | [`Bytes`] |
//! | Lend bytes to be read or written in place, through `unsafe` | [`Lendable`] |
//! | Sleep until a peer changes a word, and wake a peer | [`futex_wait`], [`futex_wake`], [`Deadline`] |
//! | Read memory this process may not write | [`RoBytes`], [`RoLendable`], [`RoWord32`], [`RoWord64`] |
//! | Refuse a peer's fd whose pages the peer could take away | [`verify_received`] |
//! | Ask about an fd that arrived from a peer | [`region_size`], [`shrink_sealed`], [`is_ashmem_fd`], [`ashmem_size`], [`ashmem_write_protected`] |
//!
//! The last row is what libcutils answers for libfmq (`ashmem-dev.cpp`),
//! with the same answers; `rsbinder`'s shared-memory code calls
//! [`is_ashmem_fd`], [`ashmem_size`] and [`ashmem_write_protected`] from here rather than keeping a
//! second copy that could drift, and makes, seals and maps its heaps with
//! the first two rows.
//!
//! # What is safe and what is not
//!
//! Creating, sealing, mapping, carving, and every access through a piece
//! are safe. A mapping gives out no address: its bytes are reached only
//! through the pieces [`Carve`] hands out, and the module holds the rule
//! every user of shared memory in Rust must keep — every access is atomic,
//! and no byte is accessed at two sizes at once through one mapping — so
//! that its users need not (see [`Mapping`]). A peer that ignores the
//! protocol can then make the data wrong, not the program undefined. The
//! `unsafe` that remains is a protocol's own: [`Lendable`]'s slices, for a
//! protocol that lends a region to one party at a time, and [`Element`],
//! the promise that any bytes are a valid value of a type.
//!
//! [`Mapping::map`] validates nothing a peer sent: the mapping is as large
//! as the caller asks. Check the fd
//! first — [`verify_received`] for a memfd whose pages the peer must not be
//! able to take away, or size and seals one by one ([`region_size`],
//! [`seals`]) for a protocol with other rules, as libfmq's are.
//!
//! # Platforms
//!
//! memfd, seals, [`share_read_only`] and futex are Linux, Android and
//! FreeBSD ([`SUPPORTED`]); elsewhere those functions return
//! [`Error::Unsupported`](crate::Error::Unsupported). FreeBSD differs in
//! four places, each told where it applies:
//!
//! | | Linux and Android | FreeBSD |
//! |---|---|---|
//! | Read-only for a peer while the owner writes ([`share_read_only`]) | [`Seals::FUTURE_WRITE`], on the file | capsicum rights, on the fd |
//! | Wait and wake on a word of a read-only mapping ([`RO_WAIT`]) | yes | no: `EFAULT`, and [`RoWord32::wait`] is `Unsupported` |
//! | Wake mask ([`futex_wake`]'s `bits`) | honored | every waiter on the word wakes |
//! | [`verify_received`] | seals, tmpfs, no hole | seals and size only |
//!
//! `RoWord64`
//! apart, none of the module needs 64-bit atomics, so a Linux target without
//! them (`armv5te-unknown-linux-gnueabi`) has the rest. [`futex_wake`] has one
//! more condition on a 32-bit Linux target that rustix serves through libc
//! instead of its own system calls (x32 and AArch64 ILP32 excepted): there
//! the call is the `futex_time64` system call, which Linux has from 5.1, and
//! an older kernel answers `ENOSYS`. rustix goes through libc by default for
//! PowerPC, MIPS and every architecture it has no inline assembly for
//! (`powerpc-unknown-linux-gnu`, `mips-unknown-linux-gnu`,
//! `sparc-unknown-linux-gnu`), and for any other target when it is built
//! with its `use-libc` feature or `--cfg rustix_use_libc`.
//!
//! [`Mapping`] needs only `mmap` and [`Deadline`] only `CLOCK_MONOTONIC`,
//! which macOS has too. On WASI (`wasm32-wasip1`), where this crate has
//! neither, [`Mapping::map`] returns `Unsupported` and [`Deadline::after`]
//! returns `None`; [`Mapping::heap`] works everywhere. [`Bytes`] is atomic
//! loads and stores and has no condition of its own. [`RoWord64`] has a
//! value where an 8-byte load does not write: the 64-bit architectures,
//! 32-bit x86 with SSE2 and 32-bit ARM with 64-bit atomics (its
//! documentation gives the grounds for each). On any other target the name
//! is a type with no value, [`RoWord64::PRESENT`] is `false` and
//! [`RoCarve::word64`] returns `Unsupported`, so a caller compiles
//! everywhere and refuses at run time; likewise [`Carve::word64`] on a
//! target without 64-bit atomics.

#![expect(
    unsafe_code,
    reason = "shm is where addresses of shared memory become atomics"
)]

use std::os::fd::BorrowedFd;

use crate::error::Result;

mod element;
mod futex;
mod mapping;
mod memfd;
mod piece;
mod read_only;
// Workspace-internal (`rsbinder::stream`, `rsbinder-topic`), outside the tier; see its module doc.
#[doc(hidden)]
pub mod spin;
mod word;

pub(crate) use element::bytes_of_mut;
pub use element::Element;
pub use futex::{futex_wait, futex_wake, Deadline};
pub use mapping::{Mapping, RoMapping};
pub use memfd::{
    add_seals, create, seal_unsupported, seals, verify_received, CreateOptions, Seals, KERNEL_SEALS,
};
pub use read_only::{share_read_only, write_refused};

/// Whether this target makes memfds, seals them, hands them on read-only
/// ([`share_read_only`]) and waits on a word of a writable shared mapping
/// across processes: Linux, Android and FreeBSD.
///
/// It is what a protocol over shared memory tests before anything else, in
/// place of naming the systems. A protocol whose waiter maps the word
/// read-only also needs [`RO_WAIT`].
pub const SUPPORTED: bool = cfg!(any(
    target_os = "linux",
    target_os = "android",
    target_os = "freebsd"
));

/// Whether a wait and a wake work on a word of a read-only mapping
/// ([`RoWord32::wait`], [`RoWord32::wake`]): Linux and Android.
///
/// FreeBSD's `_umtx_op` answers such a word with `EFAULT`, so there a
/// process that may only read a word cannot sleep on it, and a protocol
/// wakes it another way (rsbinder-topic uses a socket).
pub const RO_WAIT: bool = cfg!(any(target_os = "linux", target_os = "android"));
pub use piece::{
    ring_parts, AtomicU64, Bytes, Carve, Lendable, RoBytes, RoCarve, RoLendable, Word, WordType,
    Words,
};
// A glob: `RoWord64` is there only on the architectures `word.rs` names.
pub use word::*;

/// libcutils `__ashmem_is_ashmem`: is `fd` open on the ashmem character
/// device? Always `false` off Android. A peer-supplied fd must pass this
/// before any ashmem ioctl is sent to it — another driver could interpret
/// the request number its own way.
#[cfg(target_os = "android")]
pub fn is_ashmem_fd(fd: BorrowedFd<'_>) -> bool {
    let Ok(st) = rustix::fs::fstat(fd) else {
        return false;
    };
    if !is_char_device(&st) {
        return false;
    }
    ashmem_rdev().is_some_and(|rdev| st.st_rdev == rdev)
}

/// libcutils `__ashmem_is_ashmem`: is `fd` open on the ashmem character
/// device? Always `false` off Android.
#[cfg(not(target_os = "android"))]
pub fn is_ashmem_fd(_fd: BorrowedFd<'_>) -> bool {
    false
}

/// The ashmem rdev as libcutils `__init_ashmem_rdev` finds and caches it (boot_id node first).
#[cfg(target_os = "android")]
fn ashmem_rdev() -> Option<u64> {
    static RDEV: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    if let Some(rdev) = RDEV.get() {
        return Some(*rdev);
    }
    let boot_id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok();
    let with_boot_id = boot_id.map(|id| format!("/dev/ashmem{}", id.trim()));
    let rdev = with_boot_id
        .iter()
        .map(String::as_str)
        .chain(["/dev/ashmem"])
        .find_map(|path| rustix::fs::stat(path).ok())
        .filter(is_char_device)
        .map(|dev| dev.st_rdev)?;
    let _ = RDEV.set(rdev);
    Some(rdev)
}

// Not `st_mode & libc::S_IFMT`: the two differ in width on 32-bit Android.
#[cfg(target_os = "android")]
fn is_char_device(st: &rustix::fs::Stat) -> bool {
    rustix::fs::FileType::from_raw_mode(st.st_mode) == rustix::fs::FileType::CharacterDevice
}

/// `_IO(0x77, nr)` on `fd`: the ioctl's return value, or `BadValue` when `fd` is not ashmem.
#[cfg(target_os = "android")]
fn ashmem_query(fd: BorrowedFd<'_>, request: libc::c_ulong) -> Result<u64> {
    use std::os::fd::AsRawFd;
    if !is_ashmem_fd(fd) {
        return Err(crate::Error::BadValue("not an ashmem fd"));
    }
    // SAFETY: `fd` is a verified ashmem fd; the request takes no pointer (`0` fills the vararg).
    let r = unsafe { libc::ioctl(fd.as_raw_fd(), request as _, 0) };
    if r < 0 {
        return Err(crate::Error::Os(crate::error::errno_of(
            &std::io::Error::last_os_error(),
        )));
    }
    Ok(r as u64)
}

/// libcutils `ashmem_get_size_region`: the size of an ashmem region, read
/// with `ASHMEM_GET_SIZE`. `BadValue` when `fd` is not ashmem — which is
/// always the case off Android.
#[cfg(target_os = "android")]
pub fn ashmem_size(fd: BorrowedFd<'_>) -> Result<u64> {
    // `ASHMEM_GET_SIZE` = `_IO(0x77, 4)`.
    ashmem_query(fd, 0x7704)
}

/// libcutils `ashmem_get_size_region`. `BadValue` when `fd` is not ashmem —
/// which is always the case off Android.
#[cfg(not(target_os = "android"))]
pub fn ashmem_size(_fd: BorrowedFd<'_>) -> Result<u64> {
    Err(crate::Error::BadValue("not an ashmem fd"))
}

/// Whether an ashmem region can no longer be mapped for writing: libcutils
/// `ashmem_get_prot_region` (`ASHMEM_GET_PROT_MASK`) without `PROT_WRITE`.
/// It is to ashmem what [`Seals::WRITE`] is to a memfd, which ashmem has no
/// seals to answer with. `BadValue` when `fd` is not ashmem — which is
/// always the case off Android.
#[cfg(target_os = "android")]
pub fn ashmem_write_protected(fd: BorrowedFd<'_>) -> Result<bool> {
    // `ASHMEM_GET_PROT_MASK` = `_IO(0x77, 6)`.
    Ok(ashmem_query(fd, 0x7706)? & libc::PROT_WRITE as u64 == 0)
}

/// libcutils `ashmem_get_prot_region` without `PROT_WRITE`. `BadValue` when
/// `fd` is not ashmem — which is always the case off Android.
#[cfg(not(target_os = "android"))]
pub fn ashmem_write_protected(_fd: BorrowedFd<'_>) -> Result<bool> {
    Err(crate::Error::BadValue("not an ashmem fd"))
}

/// The byte length of the object behind `fd`: `st_size` when it is
/// non-zero, otherwise the ashmem size (ashmem reports `st_size == 0`).
/// `BadValue` for an fd that is neither.
pub fn region_size(fd: BorrowedFd<'_>) -> Result<u64> {
    let st = rustix::fs::fstat(fd).map_err(crate::error::os)?;
    if st.st_size > 0 {
        return Ok(st.st_size as u64);
    }
    ashmem_size(fd)
}

/// Whether `fd` carries `F_SEAL_SHRINK`, so no holder can truncate it under
/// a live mapping. `false` when the fd does not support seals at all, which
/// is every fd where memfd seals do not exist.
pub fn shrink_sealed(fd: BorrowedFd<'_>) -> bool {
    seals(fd).is_ok_and(|s| s.contains(Seals::SHRINK))
}

#[cfg(all(test, target_os = "android"))]
mod ashmem_tests {
    use super::*;
    use std::os::fd::{AsFd, AsRawFd};

    /// `_IOW(0x77, nr, size_t)`: `ASHMEM_SET_SIZE` is 3, `ASHMEM_SET_PROT_MASK` is 5.
    fn set(file: &std::fs::File, nr: libc::c_ulong, value: usize) {
        let request =
            (1 << 30) | ((std::mem::size_of::<usize>() as libc::c_ulong) << 16) | 0x7700 | nr;
        // SAFETY: an open ashmem fd; both requests take their argument by value, not a pointer.
        let r = unsafe { libc::ioctl(file.as_raw_fd(), request as _, value) };
        assert_eq!(
            r,
            0,
            "ashmem request {nr}: {}",
            std::io::Error::last_os_error()
        );
    }

    /// A one-page region as libcutils `__ashmem_open` makes it; `None` without an ashmem device.
    fn region() -> Option<std::fs::File> {
        let boot_id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
        let open = |path: &str| {
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)
        };
        let file = open(&format!("/dev/ashmem{}", boot_id.trim()))
            .or_else(|_| open("/dev/ashmem"))
            .ok()?;
        set(&file, 3, rustix::param::page_size());
        Some(file)
    }

    #[test]
    fn a_region_answers_its_size_and_whether_it_takes_writes() {
        let Some(file) = region() else {
            eprintln!("SKIP: no ashmem device");
            return;
        };
        let fd = file.as_fd();
        assert!(is_ashmem_fd(fd));
        assert_eq!(ashmem_size(fd), Ok(rustix::param::page_size() as u64));
        assert_eq!(ashmem_write_protected(fd), Ok(false));
        set(&file, 5, libc::PROT_READ as usize);
        assert_eq!(ashmem_write_protected(fd), Ok(true));
        eprintln!("RAN: ashmem prot mask");
    }

    #[test]
    fn a_memfd_is_not_asked() {
        let memfd = create(4096, &CreateOptions::new("not-ashmem")).unwrap();
        let not_ashmem = crate::Error::BadValue("not an ashmem fd");
        assert_eq!(ashmem_size(memfd.as_fd()), Err(not_ashmem));
        assert_eq!(ashmem_write_protected(memfd.as_fd()), Err(not_ashmem));
    }
}
