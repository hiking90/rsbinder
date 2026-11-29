// Copyright 2026 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! A memfd its owner keeps writing, handed to a peer that may only read it.

#[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
use std::os::fd::AsFd;
use std::os::fd::{BorrowedFd, OwnedFd};

use super::{is_ashmem_fd, seals, Seals};
use crate::error::Result;

/// Seal `fd`, a memfd this process has mapped writable, with `seals` and
/// make it the fd a peer maps read-only: no holder of the returned fd, or of
/// a duplicate of it, can make a writable mapping.
///
/// The fd is taken and given back so that the owner keeps no other: the
/// mapping it made first stays writable, and with this fd it can make no
/// second one. An owner that must keep a writable fd passes a duplicate
/// (`try_clone`), and is then the one holder that can write.
///
/// * Linux and Android: `seals` and [`Seals::FUTURE_WRITE`] go on the file
///   in one [`add_seals`](super::add_seals), and the same fd comes back. The seal is the
///   file's, so every fd of it is refused a new writable mapping, the
///   owner's included.
/// * FreeBSD, which has no such seal: the fd's capsicum rights are cut to
///   reading, mapping for reading, `fstat`, `fstatfs` and `fcntl`
///   (`cap_rights_limit`), then `seals` go on. A right cut from an fd stays
///   cut in every duplicate of it, in this process or one it reaches over a
///   socket, and cannot be given back. The limit is the fd's, not the
///   file's: an fd of the file made before the call keeps its rights.
///
/// [`Seals::FUTURE_WRITE`] in `seals` is ignored; it is this function's to
/// add where it exists.
///
/// # Errors
///
/// [`Error::Unsupported`](crate::Error::Unsupported) where the protection
/// cannot be had, and then nothing was applied: a Linux kernel without
/// `F_SEAL_FUTURE_WRITE` (before 5.1), a FreeBSD kernel built without
/// `options CAPABILITIES`, any other target. Any other failure of
/// [`add_seals`](super::add_seals) or `cap_rights_limit` as it is.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn share_read_only(fd: OwnedFd, seals: Seals) -> Result<OwnedFd> {
    let with_write = seals.union(Seals::FUTURE_WRITE);
    match super::add_seals(fd.as_fd(), with_write) {
        Err(e) if super::seal_unsupported(with_write, &e) => Err(crate::Error::Unsupported),
        other => other.map(|()| fd),
    }
}

/// Seal `fd` and make it the fd a peer maps read-only (the FreeBSD form; see the Linux one).
#[cfg(target_os = "freebsd")]
pub fn share_read_only(fd: OwnedFd, seals: Seals) -> Result<OwnedFd> {
    // The limit first: a kernel without capsicum answers it, and nothing is applied then.
    capsicum::limit_to_reading(fd.as_fd())?;
    super::add_seals(fd.as_fd(), seals.difference(Seals::FUTURE_WRITE))?;
    Ok(fd)
}

/// Make `fd` the fd a peer maps read-only. [`Error::Unsupported`](crate::Error::Unsupported)
/// on this target.
#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "freebsd")))]
pub fn share_read_only(fd: OwnedFd, seals: Seals) -> Result<OwnedFd> {
    let _ = (fd, seals);
    Err(crate::Error::Unsupported)
}

/// Whether no writable mapping can be made of `fd`, by what the fd and its
/// file report: an fd not open `O_RDWR` (`mmap` gives `PROT_WRITE`
/// `MAP_SHARED` to no other), an ashmem region whose protection mask has no
/// `PROT_WRITE`, a file sealed with [`Seals::WRITE`] or
/// [`Seals::FUTURE_WRITE`], and on FreeBSD an fd whose capsicum rights lack
/// `CAP_MMAP_W`. What [`share_read_only`] returns answers `true` on the
/// targets it works on.
///
/// `false` when nothing says so, including when the questions fail: the fd
/// is then taken as writable. A `true` says nothing about other fds of the
/// file on FreeBSD (see [`share_read_only`]).
pub fn write_refused(fd: BorrowedFd<'_>) -> bool {
    use rustix::fs::OFlags;
    if rustix::fs::fcntl_getfl(fd).is_ok_and(|fl| fl & OFlags::ACCMODE != OFlags::RDWR) {
        return true;
    }
    // ashmem answers `F_GET_SEALS` with `EINVAL`; its read-only state is the prot mask.
    if is_ashmem_fd(fd) {
        return super::ashmem_write_protected(fd).unwrap_or(false);
    }
    #[cfg(target_os = "freebsd")]
    if !capsicum::may_map_writable(fd) {
        return true;
    }
    seals(fd).is_ok_and(|s| s.intersects(Seals::WRITE.union(Seals::FUTURE_WRITE)))
}

#[cfg(target_os = "freebsd")]
mod capsicum {
    use std::mem::MaybeUninit;
    use std::os::fd::{AsRawFd, BorrowedFd};

    use crate::error::{errno_of, Error, Result};

    /// Cut `fd`'s rights to what a reader of a mapping needs (`cap_rights_limit`).
    pub(super) fn limit_to_reading(fd: BorrowedFd<'_>) -> Result<()> {
        let mut rights = MaybeUninit::<libc::cap_rights_t>::uninit();
        // SAFETY: `cap_rights_init` fills `rights`; the list of rights ends with 0, as its macro's.
        unsafe {
            libc::__cap_rights_init(
                libc::CAP_RIGHTS_VERSION,
                rights.as_mut_ptr(),
                libc::CAP_MMAP_R,
                libc::CAP_FSTAT,
                libc::CAP_FSTATFS,
                libc::CAP_FCNTL,
                0u64,
            )
        };
        // SAFETY: initialised by the call above, which aborts rather than return with it unset.
        let rights = unsafe { rights.assume_init() };
        // SAFETY: `fd` is open for the call; `rights` is a live, initialised set.
        if unsafe { libc::cap_rights_limit(fd.as_raw_fd(), &rights) } == 0 {
            return Ok(());
        }
        let errno = errno_of(&std::io::Error::last_os_error());
        // A kernel without `options CAPABILITIES`.
        if errno.raw() == libc::ENOSYS {
            return Err(Error::Unsupported);
        }
        Err(Error::Os(errno))
    }

    /// Whether `fd`'s rights allow a writable mapping; `true` when they cannot be read.
    pub(super) fn may_map_writable(fd: BorrowedFd<'_>) -> bool {
        let mut rights = MaybeUninit::<libc::cap_rights_t>::uninit();
        // SAFETY: `fd` is open for the call; on success the kernel has filled `rights`.
        let got = unsafe {
            libc::__cap_rights_get(
                libc::CAP_RIGHTS_VERSION,
                fd.as_raw_fd(),
                rights.as_mut_ptr(),
            )
        };
        if got != 0 {
            return true;
        }
        // SAFETY: filled by the successful call above.
        let rights = unsafe { rights.assume_init() };
        // SAFETY: a live, initialised set; the list of rights ends with 0, as its macro's.
        unsafe { libc::__cap_rights_is_set(&rights, libc::CAP_MMAP_W, 0u64) }
    }
}

#[cfg(all(
    test,
    any(target_os = "linux", target_os = "android", target_os = "freebsd")
))]
mod tests {
    use super::super::{create, CreateOptions, Mapping, RoMapping};
    use super::*;

    fn page() -> u64 {
        rustix::param::page_size() as u64
    }

    #[test]
    fn the_shared_fd_maps_for_reading_and_never_for_writing() {
        let fd = create(page(), &CreateOptions::new("ro").populate(true)).unwrap();
        let owner = Mapping::map(fd.as_fd(), 0, page()).unwrap();
        assert!(!write_refused(fd.as_fd()));
        let shared = share_read_only(fd, Seals::SHRINK | Seals::GROW | Seals::SEAL).unwrap();
        assert!(write_refused(shared.as_fd()));
        assert!(Mapping::map(shared.as_fd(), 0, page()).is_err());
        let dup = shared.try_clone().unwrap();
        assert!(write_refused(dup.as_fd()));
        assert!(Mapping::map(dup.as_fd(), 0, page()).is_err());
        // The owner's mapping made before keeps writing, and the shared fd sees it.
        let word = owner.carve().word32(0).unwrap();
        word.store(7, std::sync::atomic::Ordering::Relaxed);
        let reader = RoMapping::map(shared.as_fd(), 0, page()).unwrap();
        assert_eq!(reader.carve().word32(0).unwrap().load(), 7);
        let s = seals(shared.as_fd()).unwrap();
        assert!(
            s.contains(Seals::SHRINK | Seals::GROW | Seals::SEAL),
            "{s:?}"
        );
    }

    #[test]
    fn a_shared_fd_passes_the_received_checks() {
        let fd = create(page(), &CreateOptions::new("ro").populate(true)).unwrap();
        let _owner = Mapping::map(fd.as_fd(), 0, page()).unwrap();
        let shared = share_read_only(fd, Seals::SHRINK | Seals::GROW | Seals::SEAL).unwrap();
        assert_eq!(super::super::verify_received(shared.as_fd()), Ok(page()));
    }

    #[test]
    fn a_new_memfd_is_not_write_refused_and_a_read_only_open_is() {
        let fd = create(page(), &CreateOptions::new("rw")).unwrap();
        assert!(!write_refused(fd.as_fd()));
        let file = std::fs::File::open("/dev/null").unwrap();
        assert!(write_refused(file.as_fd()));
    }
}

#[cfg(all(test, target_os = "freebsd"))]
mod freebsd_tests {
    use super::super::{add_seals, create, CreateOptions, Mapping};
    use super::*;
    use crate::Error;

    fn page() -> u64 {
        rustix::param::page_size() as u64
    }

    #[test]
    fn a_seal_freebsd_does_not_enforce_is_refused_and_never_reported() {
        let fd = create(page(), &CreateOptions::new("bsd")).unwrap();
        assert_eq!(
            add_seals(fd.as_fd(), Seals::FUTURE_WRITE),
            Err(Error::Os(crate::error::EINVAL))
        );
        assert!(super::super::seal_unsupported(
            Seals::FUTURE_WRITE,
            &add_seals(fd.as_fd(), Seals::FUTURE_WRITE).unwrap_err()
        ));
        // The kernel takes the bit when asked directly; `seals` does not report it.
        rustix::fs::fcntl_add_seals(fd.as_fd(), rustix::fs::SealFlags::from_bits_retain(0x10))
            .unwrap();
        assert_eq!(seals(fd.as_fd()), Ok(Seals::empty()));
        assert!(!write_refused(fd.as_fd()));
        assert!(Mapping::map(fd.as_fd(), 0, page()).is_ok());
    }

    #[test]
    fn the_limit_holds_against_every_way_to_write() {
        let fd = create(page(), &CreateOptions::new("bsd")).unwrap();
        let _owner = Mapping::map(fd.as_fd(), 0, page()).unwrap();
        let shared = share_read_only(fd, Seals::SHRINK | Seals::GROW).unwrap();
        assert!(rustix::io::pwrite(&shared, b"x", 0).is_err());
        assert!(rustix::fs::ftruncate(&shared, 0).is_err());
        let mut b = [0u8; 1];
        assert_eq!(rustix::io::pread(&shared, &mut b, 0), Ok(1));
        // Rights are not given back, to the fd or to a duplicate.
        assert!(capsicum::limit_to_reading(shared.as_fd()).is_ok());
        assert!(!capsicum::may_map_writable(shared.as_fd()));
        let dup = shared.try_clone().unwrap();
        assert!(!capsicum::may_map_writable(dup.as_fd()));
    }

    #[test]
    fn a_write_seal_on_a_memfd_nobody_maps_refuses_writing() {
        let fd = create(page(), &CreateOptions::new("bsd")).unwrap();
        add_seals(fd.as_fd(), Seals::WRITE | Seals::SHRINK).unwrap();
        assert!(write_refused(fd.as_fd()));
        assert!(Mapping::map(fd.as_fd(), 0, page()).is_err());
    }
}
