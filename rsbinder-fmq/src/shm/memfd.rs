// Copyright 2026 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

use std::fmt;
use std::os::fd::{BorrowedFd, OwnedFd};

use crate::error::{Error, Result};

/// A set of memfd seals: the `F_SEAL_*` bits of `fcntl(F_ADD_SEALS)` and
/// `fcntl(F_GET_SEALS)`.
///
/// The constants carry the kernel's bit values (`include/uapi/linux/fcntl.h`),
/// which are the same on every architecture, so [`bits`](Self::bits) can go
/// on the wire or into a log as is. A bit this type has no name for is kept:
/// [`seals`] reports whatever the kernel reports — on Linux and Android. FreeBSD
/// gives the first four the same values and enforces nothing else: its kernel
/// records any other bit it is given, [`Seals::FUTURE_WRITE`] included, and
/// then lets the file be written. There [`add_seals`] refuses those bits and
/// [`seals`] does not report them ([`KERNEL_SEALS`]).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Seals(u32);

impl Seals {
    /// `F_SEAL_SEAL`: no further seal can be added.
    pub const SEAL: Seals = Seals(0x0001);
    /// `F_SEAL_SHRINK`: the file cannot be made smaller, so a mapping of it
    /// cannot lose pages.
    pub const SHRINK: Seals = Seals(0x0002);
    /// `F_SEAL_GROW`: the file cannot be made larger.
    pub const GROW: Seals = Seals(0x0004);
    /// `F_SEAL_WRITE`: no write and no writable mapping. The kernel refuses
    /// to add it (`EBUSY`) while a shared mapping made through a writable fd
    /// exists, read-only ones included.
    pub const WRITE: Seals = Seals(0x0008);
    /// `F_SEAL_FUTURE_WRITE`: no new write and no new writable mapping;
    /// writable mappings made before the seal keep working. Linux 5.1, and
    /// the Android common kernels from 4.14 on. An older kernel answers
    /// `EINVAL` to [`add_seals`], and so does FreeBSD, which has no such
    /// seal; [`share_read_only`](super::share_read_only) is how a memory the
    /// owner keeps writing reaches a peer read-only on every target.
    pub const FUTURE_WRITE: Seals = Seals(0x0010);

    /// No seal.
    pub const fn empty() -> Self {
        Seals(0)
    }

    /// The set with exactly these kernel bits, unknown ones included.
    pub const fn from_bits(bits: u32) -> Self {
        Seals(bits)
    }

    /// The kernel's bit values.
    pub const fn bits(self) -> u32 {
        self.0
    }

    /// Whether no seal is set.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Whether every seal of `other` is in this set.
    pub const fn contains(self, other: Seals) -> bool {
        self.0 & other.0 == other.0
    }

    /// Whether any seal of `other` is in this set.
    pub const fn intersects(self, other: Seals) -> bool {
        self.0 & other.0 != 0
    }

    /// The seals of either set (`|` in a `const` context).
    pub const fn union(self, other: Seals) -> Seals {
        Seals(self.0 | other.0)
    }

    /// This set without the seals of `other`.
    pub const fn difference(self, other: Seals) -> Seals {
        Seals(self.0 & !other.0)
    }
}

impl std::ops::BitOr for Seals {
    type Output = Seals;
    fn bitor(self, other: Seals) -> Seals {
        self.union(other)
    }
}

impl std::ops::BitOrAssign for Seals {
    fn bitor_assign(&mut self, other: Seals) {
        *self = self.union(other);
    }
}

impl fmt::Debug for Seals {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const NAMES: [(Seals, &str); 5] = [
            (Seals::SEAL, "SEAL"),
            (Seals::SHRINK, "SHRINK"),
            (Seals::GROW, "GROW"),
            (Seals::WRITE, "WRITE"),
            (Seals::FUTURE_WRITE, "FUTURE_WRITE"),
        ];
        let mut rest = *self;
        let mut set = f.debug_set();
        for (seal, name) in NAMES {
            if rest.contains(seal) {
                set.entry(&format_args!("{name}"));
                rest = rest.difference(seal);
            }
        }
        if !rest.is_empty() {
            set.entry(&format_args!("{:#x}", rest.bits()));
        }
        set.finish()
    }
}

/// How [`create`] makes a memfd.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct CreateOptions<'a> {
    /// The name `memfd_create` gives the file. It shows up as
    /// `/memfd:<name>` under `/proc/<pid>/fd` and in `/proc/<pid>/maps`,
    /// and has no other meaning: two memfds may share a name.
    pub name: &'a str,
    /// Allocate every page now (`fallocate`). The memory is then charged to
    /// the creating process, and a peer that touches a page for the first
    /// time cannot be the one that runs out of memory — or the one a memory
    /// cgroup kills. Without it the file is sparse and pages appear on
    /// first touch.
    ///
    /// On FreeBSD this writes zeros, as [`populate`](field@Self::populate)
    /// does: `posix_fallocate` on a memfd succeeds there and allocates no
    /// page (`st_blocks` stays 0 until the pages are written).
    pub allocate: bool,
    /// Write zeros over the whole file now, so that every page is allocated
    /// and holds data. This is what [`verify_received`] asks of a peer's
    /// memfd. `allocate` alone does not give it: the kernel reports a page
    /// that `fallocate` reserved and nothing has touched yet as a hole
    /// (`lseek(SEEK_HOLE)`), as it does one that was never allocated. The
    /// cost is one pass of writes over the file's size.
    pub populate: bool,
}

impl<'a> CreateOptions<'a> {
    /// A sparse memfd named `name`.
    pub const fn new(name: &'a str) -> Self {
        Self {
            name,
            allocate: false,
            populate: false,
        }
    }

    /// Set [`allocate`](field@Self::allocate).
    pub const fn allocate(mut self, allocate: bool) -> Self {
        self.allocate = allocate;
        self
    }

    /// Set [`populate`](field@Self::populate).
    pub const fn populate(mut self, populate: bool) -> Self {
        self.populate = populate;
        self
    }
}

/// A new memfd of exactly `size` bytes that accepts seals
/// (`MFD_CLOEXEC | MFD_ALLOW_SEALING`), with none of the seals [`Seals`]
/// names applied yet. A kernel run with `vm.memfd_noexec` set adds
/// `F_SEAL_EXEC` (`0x20`) of its own, which [`seals`] then reports.
///
/// `size` is used as given; round it to the page size first when the peer
/// expects that (libfmq and `MemoryHeapBase` both do). Seals go on with
/// [`add_seals`] — after this process has made its own writable
/// [`Mapping`](super::Mapping), when [`Seals::FUTURE_WRITE`] is among them,
/// since that seal refuses the mapping too.
///
/// # Errors
///
/// The failing system call's error as [`Error::Os`]:
/// `memfd_create` (`EINVAL` for a name with an interior NUL or longer than
/// 249 bytes, `EMFILE`), `ftruncate`, or with
/// [`allocate`](field@CreateOptions::allocate) `fallocate` (`ENOMEM`/`ENOSPC` when
/// the pages cannot be had, `EINVAL` for a `size` of zero), or with
/// [`populate`](field@CreateOptions::populate) `pwrite` (`ENOSPC`, `ENOMEM`).
/// On FreeBSD `allocate` is the `pwrite` of `populate`.
/// [`Error::Unsupported`] off Linux, Android and
/// FreeBSD.
#[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
pub fn create(size: u64, options: &CreateOptions<'_>) -> Result<OwnedFd> {
    use crate::error::os;
    use rustix::fs::{FallocateFlags, MemfdFlags};
    let fd = rustix::fs::memfd_create(
        options.name,
        MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
    )
    .map_err(os)?;
    rustix::fs::ftruncate(&fd, size).map_err(os)?;
    // FreeBSD's `posix_fallocate` of a memfd allocates nothing; the writes below do.
    let write_zeros = options.populate || (options.allocate && cfg!(target_os = "freebsd"));
    if options.allocate && !cfg!(target_os = "freebsd") {
        rustix::fs::fallocate(&fd, FallocateFlags::empty(), 0, size).map_err(os)?;
    }
    if write_zeros {
        // 64 KiB a call: zeros the kernel copies into each page, which marks the page as data.
        let zeros = vec![0u8; size.min(1 << 16) as usize];
        let mut at = 0;
        while at < size {
            let chunk = &zeros[..(size - at).min(zeros.len() as u64) as usize];
            match rustix::io::pwrite(&fd, chunk, at).map_err(os)? {
                0 => return Err(os(rustix::io::Errno::NOSPC)),
                written => at += written as u64,
            }
        }
    }
    Ok(fd)
}

/// A new memfd. [`Error::Unsupported`] on this
/// target, which has no memfd.
#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "freebsd")))]
pub fn create(_size: u64, _options: &CreateOptions<'_>) -> Result<OwnedFd> {
    Err(crate::Error::Unsupported)
}

/// Add `seals` to a memfd (`fcntl(F_ADD_SEALS)`).
///
/// [`Seals::FUTURE_WRITE`] refuses every writable mapping made after it,
/// the owner's included, so an owner that writes through its own mapping
/// maps first and seals second; the mapping made before the seal keeps
/// working, and its stores are seen by every peer that maps the fd.
///
/// `seals` goes on in one `F_ADD_SEALS`, [`Seals::SEAL`] included, so a set
/// that ends the sealing still gets every other seal in it.
///
/// # Errors
///
/// The kernel's answer, unchanged, as [`Error::Os`], so
/// that the caller decides what each one means:
///
/// * `EINVAL` — the kernel does not know one of the seals (in practice
///   [`Seals::FUTURE_WRITE`] before Linux 5.1), or `fd` is a writable fd of
///   a file that has no seals (a pipe, a device). Nothing was applied. A
///   caller that can do without the unknown seal retries with
///   [`Seals::difference`]; one that cannot refuses.
/// * `EPERM` — `fd` is not open for writing (the kernel checks this first,
///   so a read-only fd answers it whatever the file is), or the file
///   carries [`Seals::SEAL`], as a memfd created without
///   `MFD_ALLOW_SEALING` does ([`seals`] names the exception).
/// * `EBUSY` — [`Seals::WRITE`] while a shared mapping made through an fd
///   that is open for writing exists, an
///   [`RoMapping`](super::RoMapping) included: the kernel
///   counts every mapping `mprotect` could still make writable. Add the
///   seal before mapping, or unmap first.
///
/// On FreeBSD a mask with a bit outside [`KERNEL_SEALS`] is `EINVAL` before
/// any system call, as a Linux kernel that lacks the seal answers: the
/// FreeBSD kernel would record the bit and enforce nothing.
///
/// [`Error::Unsupported`] off Linux, Android and
/// FreeBSD.
#[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
pub fn add_seals(fd: BorrowedFd<'_>, seals: Seals) -> Result<()> {
    use rustix::fs::SealFlags;
    if !KERNEL_SEALS.contains(seals) {
        return Err(Error::Os(crate::error::EINVAL));
    }
    rustix::fs::fcntl_add_seals(fd, SealFlags::from_bits_retain(seals.bits()))
        .map_err(crate::error::os)?;
    Ok(())
}

/// Add seals to a memfd. [`Error::Unsupported`]
/// on this target.
#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "freebsd")))]
pub fn add_seals(_fd: BorrowedFd<'_>, _seals: Seals) -> Result<()> {
    Err(crate::Error::Unsupported)
}

/// Whether `error`, from [`add_seals`] with `seals`, says the kernel does not
/// know a seal of the mask: `EINVAL` for a mask holding
/// [`Seals::FUTURE_WRITE`], which Linux before 5.1 lacks, and then none of
/// the mask was applied.
///
/// A file that takes no seals answers `EINVAL` too, so this reads the answer
/// right only for a memfd the caller created. What follows is the caller's:
/// refuse, or call [`add_seals`] again with
/// `seals.difference(Seals::FUTURE_WRITE)`. On FreeBSD, which has no
/// `FUTURE_WRITE`, it is always so.
pub fn seal_unsupported(seals: Seals, error: &Error) -> bool {
    seals.contains(Seals::FUTURE_WRITE) && *error == Error::Os(crate::error::EINVAL)
}

/// The seals the kernel of this target enforces: [`add_seals`] takes no
/// other bit and [`seals`] reports no other bit.
///
/// Every bit on Linux and Android, whose kernel refuses a seal it does not
/// know (`EINVAL`). On FreeBSD the four of `<fcntl.h>`: [`Seals::SEAL`],
/// [`Seals::SHRINK`], [`Seals::GROW`] and [`Seals::WRITE`]. Its kernel keeps
/// any other bit it is given in the set `F_GET_SEALS` reports and enforces
/// none of them, so a peer could hand over a memfd that reports
/// [`Seals::FUTURE_WRITE`] and is writable. Empty on the other targets.
pub const KERNEL_SEALS: Seals = if cfg!(any(target_os = "linux", target_os = "android")) {
    Seals(u32::MAX)
} else if cfg!(target_os = "freebsd") {
    Seals(0x000f)
} else {
    Seals(0)
};

/// The seals `fd` carries (`fcntl(F_GET_SEALS)`).
///
/// # Errors
///
/// `EINVAL` as [`Error::Os`] for an fd that has no seals
/// to report: a file on a disk filesystem, a pipe, a socket, an ashmem
/// region. The kernel keeps seals for every regular file on tmpfs, not for
/// a memfd only: such a file answers [`Seals::SEAL`] alone, as a memfd
/// created without `MFD_ALLOW_SEALING` does. The exception is a memfd
/// created `MFD_NOEXEC_SEAL`, which a kernel run with `vm.memfd_noexec` set
/// makes the default: it answers `F_SEAL_EXEC` (`0x20`) in place of `SEAL`
/// and accepts further seals.
///
/// FreeBSD answers for a memfd only (a regular file is `EINVAL`), and the
/// set is cut to [`KERNEL_SEALS`]: a bit its kernel recorded and does not
/// enforce is not reported.
/// [`Error::Unsupported`] off Linux, Android and
/// FreeBSD.
#[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
pub fn seals(fd: BorrowedFd<'_>) -> Result<Seals> {
    let bits = rustix::fs::fcntl_get_seals(fd)
        .map_err(crate::error::os)?
        .bits();
    Ok(Seals(bits & KERNEL_SEALS.0))
}

/// The seals `fd` carries. [`Error::Unsupported`]
/// on this target.
#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "freebsd")))]
pub fn seals(_fd: BorrowedFd<'_>) -> Result<Seals> {
    Err(crate::Error::Unsupported)
}

/// `TMPFS_MAGIC` (`include/uapi/linux/magic.h`): the filesystem a memfd lives on.
#[cfg(any(target_os = "linux", target_os = "android"))]
const TMPFS_MAGIC: i128 = 0x0102_1994;

/// Check an fd that came from a peer before mapping it, and return the size
/// of its file: it must be a memfd whose pages are all there and can no
/// longer be taken away.
///
/// A mapping of a peer's fd is memory the peer still has a hand on. These
/// four checks leave the peer no way to take a page of that memory away: a
/// later access finds neither a shorter file nor a missing page.
///
/// 1. The file answers `F_GET_SEALS`. Only shmem files, and hugetlbfs files
///    from Linux 4.16, do, so a file on a disk or on FUSE — where touching a
///    page waits for a daemon the peer runs — stops here, as does a pipe, a
///    socket or an ashmem region.
/// 2. Its filesystem is tmpfs (`fstatfs`). A hugetlbfs memfd of Linux 4.16
///    or later passes the first check, and an access to one raises `SIGBUS`
///    when the huge page pool is empty.
/// 3. It carries [`Seals::SHRINK`] and a write seal, [`Seals::FUTURE_WRITE`]
///    or [`Seals::WRITE`]. `SHRINK` rules out a truncation, which would make
///    an access past the new end a `SIGBUS`; the write seal rules out
///    punching a hole, which the kernel treats as a write. A regular file on
///    a tmpfs mount passes the first two checks and stops here: it carries
///    [`Seals::SEAL`] alone.
/// 4. It is not empty and has no hole (`lseek(SEEK_HOLE)` finds none before
///    the end): every page holds data, in memory or swapped out. With the
///    third check that stays so, and an access never has to allocate a page
///    for a hole — which is charged to the process that touches it, and ends
///    in `SIGBUS` or the OOM killer when it fails.
///
/// The fourth check asks for more than allocation. To the kernel a page that
/// `fallocate` reserved and nothing has read or written yet is a hole too,
/// so a memfd made with [`CreateOptions::allocate`](field@CreateOptions::allocate)
/// alone is refused. The file's block count (`st_blocks`) would accept it,
/// and is not used because it also counts pages allocated past the end of
/// the file (`fallocate` with `FALLOC_FL_KEEP_SIZE`): a peer could present a
/// file that is one hole with the block count of a full one.
///
/// Make a memfd that passes with [`create`] and
/// [`CreateOptions::populate`](field@CreateOptions::populate), then
/// [`add_seals`] with [`Seals::SHRINK`] and a write seal.
///
/// The caller compares the returned size with what its protocol needs and
/// then maps; with the `SHRINK` seal the size cannot go below it afterwards.
/// What the checks do not cover: the content, which is the peer's to write
/// if it kept a writable mapping from before a `FUTURE_WRITE` seal, and a
/// page that is swapped out. An access to one waits for the swap device and
/// allocates a page — charged to the memory cgroup that owned the page when
/// it was swapped out, or to the toucher's once that cgroup is gone — and
/// raises `SIGBUS` when the read fails. The peer can put its pages there
/// itself: `madvise(MADV_PAGEOUT)` swaps out a page that no other process
/// has touched through a mapping yet. A caller that cannot accept a swap-in
/// under its access locks the mapping (`mlock`).
///
/// The fourth check moves the file offset and puts it back. The offset
/// belongs to the open file description, which the peer shares; a peer that
/// reads or writes the fd with `read`/`write` at the same moment may see it
/// moved. A memfd that is only mapped has no use for the offset.
///
/// # Errors
///
/// [`Error::BadValue`], naming the check, for an fd
/// that fails one. Any other failure of a system call as
/// [`Error::Os`]: the fd is not verified, and that
/// includes an `fstatfs` the kernel denies (SELinux, a seccomp filter).
/// [`Error::Unsupported`] off Linux, Android and
/// FreeBSD.
///
/// # FreeBSD
///
/// Two of the four checks have nothing to ask there: a memfd answers
/// `fstatfs` and `lseek(SEEK_HOLE)` with `EINVAL`. What is checked is the
/// first (only a memfd answers `F_GET_SEALS`; a regular file is `EINVAL`),
/// [`Seals::SHRINK`] and a size above zero. A write seal is not asked for,
/// since FreeBSD has no seal a writing owner can add ([`Seals::WRITE`] is
/// `EBUSY` while the owner's writable mapping lives); a memfd that reaches a
/// peer read-only does so through
/// [`share_read_only`](super::share_read_only), whose limit is on the fd,
/// and [`write_refused`](super::write_refused) tells it.
///
/// What that leaves a peer that writes: it can give a page back to the
/// system (`fspacectl(SPACECTL_DEALLOC)`, which [`Seals::WRITE`] would
/// refuse), and it can hand over a memfd with pages nothing has written. A
/// read of either page finds zeros and raises no signal: the page is the
/// peer's content changing, which an untrusted peer may do anyway.
///
/// Such a read allocates a page. When memory is short the read does not
/// fail: the kernel takes back pages of this kind that nothing has written,
/// or kills a process, which it chooses by the memory each has mapped, the
/// reader's mappings of the memfd included. A memfd with every page written
/// does not change that. Memory a process holds in a memfd that nobody maps
/// counts toward no process, so a peer can run the system out of memory
/// with or without a hole, and bounding it is for the system's resource
/// limits, not for a check of the fd.
///
/// A large-page memfd (`memfd_create` with `MFD_HUGETLB`) passes too. Its
/// pages are allocated when it is sized, it gives no page back and does not
/// shrink, and a mapping whose length is not a multiple of the large page is
/// refused (`EINVAL`), so an access to one raises nothing an access to a
/// memfd of small pages does not.
#[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
pub fn verify_received(fd: BorrowedFd<'_>) -> Result<u64> {
    use crate::error::{os, EINVAL};
    use crate::Error;
    let seals = match seals(fd) {
        Ok(seals) => seals,
        Err(Error::Os(EINVAL)) => {
            return Err(Error::BadValue("received fd is not a sealable file"));
        }
        Err(e) => return Err(e),
    };
    #[cfg(any(target_os = "linux", target_os = "android"))]
    if i128::from(rustix::fs::fstatfs(fd).map_err(os)?.f_type) != TMPFS_MAGIC {
        return Err(Error::BadValue("received fd is not a tmpfs file"));
    }
    let (sealed, unsealed) = if cfg!(target_os = "freebsd") {
        (
            seals.contains(Seals::SHRINK),
            "received memfd is not sealed against shrinking",
        )
    } else {
        (
            seals.contains(Seals::SHRINK)
                && seals.intersects(Seals::WRITE.union(Seals::FUTURE_WRITE)),
            "received memfd is not sealed against shrinking and writing",
        )
    };
    if !sealed {
        return Err(Error::BadValue(unsealed));
    }
    let size = u64::try_from(rustix::fs::fstat(fd).map_err(os)?.st_size)
        .map_err(|_| Error::BadValue("received memfd has a negative size"))?;
    if size == 0 {
        return Err(Error::BadValue("received memfd is empty"));
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        use rustix::fs::SeekFrom;
        let offset = rustix::fs::tell(fd).map_err(os)?;
        let first_hole = rustix::fs::seek(fd, SeekFrom::Hole(0));
        rustix::fs::seek(fd, SeekFrom::Start(offset)).map_err(os)?;
        if first_hole.map_err(os)? != size {
            return Err(Error::BadValue("received memfd has a page without data"));
        }
    }
    Ok(size)
}

/// Check an fd that came from a peer.
/// [`Error::Unsupported`] on this target.
#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "freebsd")))]
pub fn verify_received(_fd: BorrowedFd<'_>) -> Result<u64> {
    Err(crate::Error::Unsupported)
}

#[cfg(all(
    test,
    any(target_os = "linux", target_os = "android", target_os = "freebsd")
))]
mod tests {
    use super::super::{Bytes, Mapping, RoBytes, RoMapping};
    use super::*;
    use crate::error::os;
    use crate::Error;
    use rustix::io::Errno;
    use std::os::fd::AsFd;

    fn page() -> u64 {
        rustix::param::page_size() as u64
    }

    /// The whole of a writable mapping, as one area.
    fn whole(mapping: Mapping) -> Bytes {
        let len = mapping.len();
        mapping.carve().bytes(0, len).unwrap()
    }

    /// The whole of a read-only mapping, as one area.
    fn whole_ro(mapping: RoMapping) -> RoBytes {
        let len = mapping.len();
        mapping.carve().bytes(0, len).unwrap()
    }

    fn byte_at(bytes: &RoBytes, index: usize) -> u8 {
        let mut byte = [0u8];
        bytes.load(index, &mut byte);
        byte[0]
    }

    /// `seals`, less `F_SEAL_EXEC`: a host with `vm.memfd_noexec` set puts it on every new memfd.
    fn named_seals(fd: &OwnedFd) -> Seals {
        seals(fd.as_fd())
            .unwrap()
            .difference(Seals::from_bits(0x20))
    }

    #[test]
    fn the_constants_are_the_kernel_bits() {
        use rustix::fs::SealFlags;
        let pairs = [
            (Seals::SEAL, SealFlags::SEAL),
            (Seals::SHRINK, SealFlags::SHRINK),
            (Seals::GROW, SealFlags::GROW),
            (Seals::WRITE, SealFlags::WRITE),
        ];
        // rustix names `F_SEAL_FUTURE_WRITE` on Linux only, the kernel that has it.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let pairs = pairs
            .into_iter()
            .chain([(Seals::FUTURE_WRITE, SealFlags::FUTURE_WRITE)]);
        for (ours, kernel) in pairs {
            assert_eq!(ours.bits(), kernel.bits(), "{ours:?}");
        }
    }

    #[test]
    fn a_new_memfd_has_the_size_asked_for_and_no_seal() {
        let fd = create(page() + 1, &CreateOptions::new("unit")).unwrap();
        assert_eq!(rustix::fs::fstat(&fd).unwrap().st_size as u64, page() + 1);
        assert_eq!(named_seals(&fd), Seals::empty());
    }

    #[test]
    fn allocate_backs_every_page_and_the_default_backs_none() {
        // FreeBSD counts a memfd's `st_blocks` in pages, not in 512-byte units.
        let unit = if cfg!(target_os = "freebsd") {
            page()
        } else {
            512
        };
        let blocks = |fd: &OwnedFd| rustix::fs::fstat(fd).unwrap().st_blocks as u64 * unit;
        let sparse = create(4 * page(), &CreateOptions::new("sparse")).unwrap();
        assert_eq!(blocks(&sparse), 0);
        let full = create(4 * page(), &CreateOptions::new("full").allocate(true)).unwrap();
        // At least: a host with shmem huge pages enabled may back the range with a larger folio.
        assert!(blocks(&full) >= 4 * page(), "{}", blocks(&full));
    }

    #[test]
    fn added_seals_are_reported_and_seal_refuses_more() {
        let fd = create(page(), &CreateOptions::new("unit")).unwrap();
        add_seals(fd.as_fd(), Seals::GROW | Seals::SHRINK).unwrap();
        assert_eq!(named_seals(&fd), Seals::GROW | Seals::SHRINK);
        add_seals(fd.as_fd(), Seals::SEAL).unwrap();
        assert_eq!(
            add_seals(fd.as_fd(), Seals::WRITE).unwrap_err(),
            os(Errno::PERM)
        );
    }

    #[test]
    fn an_unknown_seal_is_einval_and_applies_nothing() {
        let fd = create(page(), &CreateOptions::new("unit")).unwrap();
        let unknown = Seals::from_bits(1 << 30);
        assert_eq!(
            add_seals(fd.as_fd(), Seals::GROW | unknown).unwrap_err(),
            os(Errno::INVAL)
        );
        assert_eq!(named_seals(&fd), Seals::empty());
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn future_write_keeps_the_earlier_mapping_and_refuses_a_new_writable_one() {
        let fd = create(page(), &CreateOptions::new("unit")).unwrap();
        let owner = whole(Mapping::map(fd.as_fd(), 0, page()).unwrap());
        add_seals(fd.as_fd(), Seals::FUTURE_WRITE).unwrap();
        assert_eq!(
            Mapping::map(fd.as_fd(), 0, page()).unwrap_err(),
            os(Errno::PERM)
        );
        let reader = whole_ro(RoMapping::map(fd.as_fd(), 0, page()).unwrap());
        owner.store(0, &[0x5au8]);
        assert_eq!(byte_at(&reader, 0), 0x5a);
    }

    /// Only `EINVAL` for a mask with `FUTURE_WRITE` reads as a seal the kernel lacks.
    #[test]
    fn a_seal_is_unsupported_only_for_einval_on_a_future_write_mask() {
        let with = Seals::SHRINK | Seals::FUTURE_WRITE;
        assert!(seal_unsupported(with, &os(Errno::INVAL)));
        assert!(!seal_unsupported(Seals::SHRINK, &os(Errno::INVAL)));
        assert!(!seal_unsupported(with, &os(Errno::PERM)));
        assert!(!seal_unsupported(with, &Error::Unsupported));
    }

    #[test]
    fn write_is_ebusy_while_a_read_only_mapping_through_a_writable_fd_lives() {
        let fd = create(page(), &CreateOptions::new("unit")).unwrap();
        let reader = RoMapping::map(fd.as_fd(), 0, page()).unwrap();
        assert_eq!(
            add_seals(fd.as_fd(), Seals::WRITE).unwrap_err(),
            os(Errno::BUSY)
        );
        drop(reader);
        add_seals(fd.as_fd(), Seals::WRITE).unwrap();
    }

    #[test]
    fn an_fd_without_seals_is_einval() {
        // Not a file: a regular tmpfs file has seals, and the test binary may sit on tmpfs.
        let (socket, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
        assert_eq!(seals(socket.as_fd()).unwrap_err(), os(Errno::INVAL));
    }

    #[test]
    fn debug_names_the_seals() {
        let set = Seals::GROW | Seals::FUTURE_WRITE | Seals::from_bits(0x100);
        assert_eq!(format!("{set:?}"), "{GROW, FUTURE_WRITE, 0x100}");
        assert_eq!(format!("{:?}", Seals::empty()), "{}");
    }

    /// The seals a peer's memfd needs to pass: FreeBSD asks for no write seal.
    const PEER_SEALS: Seals = if cfg!(target_os = "freebsd") {
        Seals::SHRINK
    } else {
        Seals::SHRINK.union(Seals::FUTURE_WRITE)
    };

    /// The check that refused `fd`, by the name `verify_received` gives it.
    fn refusal(fd: BorrowedFd<'_>) -> &'static str {
        match verify_received(fd).unwrap_err() {
            Error::BadValue(check) => check,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_populated_sealed_memfd_is_accepted_and_its_offset_kept() {
        // More than one `pwrite` chunk, and an end inside a page.
        let size = (1 << 16) + 3 * page() + 128;
        let fd = create(size, &CreateOptions::new("unit").populate(true)).unwrap();
        add_seals(fd.as_fd(), PEER_SEALS).unwrap();
        rustix::fs::seek(&fd, rustix::fs::SeekFrom::Start(77)).unwrap();
        assert_eq!(verify_received(fd.as_fd()).unwrap(), size);
        assert_eq!(rustix::fs::tell(&fd).unwrap(), 77);
        // `WRITE` is a write seal too.
        let fd = create(page(), &CreateOptions::new("unit").populate(true)).unwrap();
        add_seals(fd.as_fd(), Seals::SHRINK | Seals::WRITE).unwrap();
        assert_eq!(verify_received(fd.as_fd()).unwrap(), page());
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn pages_that_were_only_reserved_are_refused() {
        let no_data = "received memfd has a page without data";
        let fd = create(4 * page(), &CreateOptions::new("unit").allocate(true)).unwrap();
        add_seals(fd.as_fd(), PEER_SEALS).unwrap();
        assert_eq!(refusal(fd.as_fd()), no_data);
        // Blocks past the end give a file that is one hole the block count of a full one.
        let fd = create(4 * page(), &CreateOptions::new("unit")).unwrap();
        let keep_size = rustix::fs::FallocateFlags::KEEP_SIZE;
        rustix::fs::fallocate(&fd, keep_size, 4 * page(), 4 * page()).unwrap();
        let st = rustix::fs::fstat(&fd).unwrap();
        assert!(st.st_blocks as u64 * 512 >= st.st_size as u64, "{st:?}");
        add_seals(fd.as_fd(), PEER_SEALS).unwrap();
        assert_eq!(refusal(fd.as_fd()), no_data);
    }

    #[test]
    fn pages_that_were_written_count_as_allocated() {
        let fd = create(2 * page(), &CreateOptions::new("unit")).unwrap();
        let owner = whole(Mapping::map(fd.as_fd(), 0, 2 * page()).unwrap());
        for index in [0, page() as usize] {
            owner.store(index, &[1u8]);
        }
        add_seals(fd.as_fd(), PEER_SEALS).unwrap();
        assert_eq!(verify_received(fd.as_fd()).unwrap(), 2 * page());
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn a_memfd_with_a_hole_is_refused() {
        // Sparse: no page yet.
        let sparse = create(4 * page(), &CreateOptions::new("unit")).unwrap();
        add_seals(sparse.as_fd(), PEER_SEALS).unwrap();
        assert_eq!(
            refusal(sparse.as_fd()),
            "received memfd has a page without data"
        );
        // Pages 0, 1 and 3 written, page 2 left out.
        let fd = create(4 * page(), &CreateOptions::new("unit")).unwrap();
        let owner = whole(Mapping::map(fd.as_fd(), 0, 4 * page()).unwrap());
        for index in [0, 1, 3] {
            owner.store(index * page() as usize, &[1u8]);
        }
        add_seals(fd.as_fd(), PEER_SEALS).unwrap();
        assert_eq!(
            refusal(fd.as_fd()),
            "received memfd has a page without data"
        );
    }

    #[cfg(target_os = "freebsd")]
    #[test]
    fn a_memfd_without_shrink_is_refused_and_a_hole_is_not_looked_for() {
        for seals in [Seals::empty(), Seals::GROW | Seals::WRITE | Seals::SEAL] {
            let fd = create(page(), &CreateOptions::new("unit").populate(true)).unwrap();
            add_seals(fd.as_fd(), seals).unwrap();
            let unsealed = "received memfd is not sealed against shrinking";
            assert_eq!(refusal(fd.as_fd()), unsealed, "{seals:?}");
        }
        // A memfd answers `lseek(SEEK_HOLE)` with `EINVAL`: no page is asked about.
        let sparse = create(4 * page(), &CreateOptions::new("unit")).unwrap();
        add_seals(sparse.as_fd(), PEER_SEALS).unwrap();
        assert_eq!(verify_received(sparse.as_fd()).unwrap(), 4 * page());
    }

    /// `fspacectl(SPACECTL_DEALLOC)` over `len` bytes of `fd` from its start.
    #[cfg(target_os = "freebsd")]
    fn give_back(fd: BorrowedFd<'_>, len: u64) -> std::io::Result<()> {
        use std::os::fd::AsRawFd;
        let range = libc::spacectl_range {
            r_offset: 0,
            r_len: len as libc::off_t,
        };
        // SAFETY: `fd` is open for the call; `range` is live and the result range is not asked for.
        let rc = unsafe {
            libc::fspacectl(
                fd.as_raw_fd(),
                libc::SPACECTL_DEALLOC,
                &range,
                0,
                std::ptr::null_mut(),
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }

    #[cfg(target_os = "freebsd")]
    #[test]
    fn a_hole_and_a_page_given_back_read_as_zeros_under_a_live_mapping() {
        let fd = create(4 * page(), &CreateOptions::new("unit")).unwrap();
        let owner = whole(Mapping::map(fd.as_fd(), 0, 4 * page()).unwrap());
        add_seals(fd.as_fd(), PEER_SEALS).unwrap();
        assert_eq!(verify_received(fd.as_fd()).unwrap(), 4 * page());
        let reader = whole_ro(RoMapping::map(fd.as_fd(), 0, 4 * page()).unwrap());
        assert_eq!(byte_at(&reader, 0), 0);
        for index in 0..4 {
            owner.store(index * page() as usize, &[7u8]);
        }
        assert_eq!(byte_at(&reader, 0), 7);
        give_back(fd.as_fd(), 2 * page()).unwrap();
        let read: Vec<u8> = (0..4)
            .map(|index| byte_at(&reader, index * page() as usize))
            .collect();
        assert_eq!(read, [0, 0, 7, 7]);
    }

    #[cfg(target_os = "freebsd")]
    #[test]
    fn a_write_seal_refuses_giving_a_page_back() {
        let fd = create(2 * page(), &CreateOptions::new("unit").populate(true)).unwrap();
        add_seals(fd.as_fd(), Seals::WRITE | Seals::SHRINK).unwrap();
        let refused = give_back(fd.as_fd(), page()).unwrap_err();
        assert_eq!(refused.raw_os_error(), Some(libc::EPERM));
    }

    #[cfg(target_os = "freebsd")]
    #[test]
    fn a_large_page_memfd_passes_and_holds_its_pages_from_the_start() {
        use rustix::fs::MemfdFlags;
        let mut sizes = [0usize; 2];
        // SAFETY: `sizes` has room for the two entries asked for.
        if unsafe { libc::getpagesizes(sizes.as_mut_ptr(), 2) } < 2 {
            return;
        }
        let large = sizes[1] as u64;
        let flags = MemfdFlags::HUGETLB | MemfdFlags::ALLOW_SEALING | MemfdFlags::CLOEXEC;
        let fd = rustix::fs::memfd_create("unit", flags).unwrap();
        // Sizing it allocates the page; a system with no run of free memory that long has none.
        match rustix::fs::ftruncate(&fd, large) {
            Err(Errno::NOMEM) => return,
            sized => sized.unwrap(),
        }
        add_seals(fd.as_fd(), PEER_SEALS).unwrap();
        assert_eq!(verify_received(fd.as_fd()).unwrap(), large);
        let refused = give_back(fd.as_fd(), large).unwrap_err();
        assert_eq!(refused.raw_os_error(), Some(libc::EOPNOTSUPP));
        assert_eq!(
            RoMapping::map(fd.as_fd(), 0, page()).err(),
            Some(os(Errno::INVAL))
        );
        let reader = whole_ro(RoMapping::map(fd.as_fd(), 0, large).unwrap());
        assert_eq!(byte_at(&reader, large as usize - 1), 0);
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn a_memfd_without_the_two_seals_is_refused() {
        let unsealed = "received memfd is not sealed against shrinking and writing";
        for seals in [
            Seals::empty(),
            Seals::SHRINK,
            Seals::FUTURE_WRITE,
            Seals::GROW | Seals::SEAL,
        ] {
            let fd = create(page(), &CreateOptions::new("unit").populate(true)).unwrap();
            add_seals(fd.as_fd(), seals).unwrap();
            assert_eq!(refusal(fd.as_fd()), unsealed, "{seals:?}");
        }
    }

    #[test]
    fn an_empty_memfd_is_refused() {
        let fd = rustix::fs::memfd_create(
            "empty",
            rustix::fs::MemfdFlags::CLOEXEC | rustix::fs::MemfdFlags::ALLOW_SEALING,
        )
        .unwrap();
        add_seals(fd.as_fd(), PEER_SEALS).unwrap();
        assert_eq!(refusal(fd.as_fd()), "received memfd is empty");
    }

    #[test]
    fn an_fd_that_is_not_a_memfd_is_refused() {
        let (socket, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
        assert_eq!(
            refusal(socket.as_fd()),
            "received fd is not a sealable file"
        );
        // A regular file: no seals on a disk, `SEAL` alone on a tmpfs mount.
        let path = std::env::temp_dir().join(format!("rsbinder-fmq-verify-{}", std::process::id()));
        std::fs::write(&path, vec![0u8; page() as usize]).unwrap();
        let file = std::fs::File::open(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        let check = refusal(file.as_fd());
        assert!(
            [
                "received fd is not a sealable file",
                "received fd is not a tmpfs file",
                "received memfd is not sealed against shrinking and writing",
            ]
            .contains(&check),
            "{check}"
        );
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn a_hugetlbfs_memfd_is_refused_as_not_tmpfs() {
        use rustix::fs::{memfd_create, MemfdFlags};
        let huge = match memfd_create("huge", MemfdFlags::CLOEXEC | MemfdFlags::HUGETLB) {
            Ok(fd) => fd,
            // No such fd to refuse: no hugetlbfs (`ENOSYS`), no huge page size, or no such flag.
            Err(Errno::NOSYS | Errno::NODEV | Errno::NOENT | Errno::INVAL) => {
                eprintln!("skipped: this kernel makes no MFD_HUGETLB memfd");
                return;
            }
            Err(e) => panic!("memfd_create(MFD_HUGETLB): {e}"),
        };
        // Seals on a hugetlbfs memfd came with Linux 4.16; before, it is refused as unsealable.
        if seals(huge.as_fd()) == Err(os(Errno::INVAL)) {
            assert_eq!(refusal(huge.as_fd()), "received fd is not a sealable file");
            return;
        }
        // It has seals to report, which is why the filesystem is asked as well.
        seals(huge.as_fd()).unwrap();
        assert_eq!(refusal(huge.as_fd()), "received fd is not a tmpfs file");
    }
}
