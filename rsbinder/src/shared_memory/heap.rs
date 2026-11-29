// Copyright 2026 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The heaps; documented in the parent module, section "Heaps".

use std::os::fd::{AsFd, OwnedFd};
#[cfg(target_os = "macos")]
use std::sync::atomic::AtomicU32;
use std::sync::atomic::{AtomicBool, Ordering};

use rsbinder_fmq::shm;

use super::{check_range, IMemoryHeap, SharedBytes, FLAG_READ_ONLY};
use crate::error::{Result, StatusCode};
use crate::file_descriptor::ParcelFileDescriptor;

/// AOSP `MemoryHeapBase::DONT_MAP_LOCALLY`: allocate the region but do
/// not map it into the owning process.
pub const FLAG_DONT_MAP_LOCALLY: u32 = 0x0000_0100;
/// AOSP `MemoryHeapBase::NO_CACHING`. Accepted for flag parity; it only
/// affects device-backed heaps, which rsbinder does not provide.
pub const FLAG_NO_CACHING: u32 = 0x0000_0200;
/// AOSP `MemoryHeapBase::FORCE_MEMFD`. Accepted for flag parity; every
/// rsbinder heap on Linux/Android is memfd-backed, so this is a no-op.
pub const FLAG_FORCE_MEMFD: u32 = 0x0000_0400;
/// AOSP `MemoryHeapBase::MEMFD_ALLOW_SEALING_FLAG`: leave the memfd
/// sealable by later holders (omit `F_SEAL_SEAL`).
pub const FLAG_MEMFD_ALLOW_SEALING: u32 = 0x0000_0800;

/// `F_SEAL_SEAL` bit as reported by [`MemoryHeapBase::seals`] (Linux/Android only).
pub const SEAL_SEAL: u32 = 0x0001;
/// `F_SEAL_SHRINK`.
pub const SEAL_SHRINK: u32 = 0x0002;
/// `F_SEAL_GROW`.
pub const SEAL_GROW: u32 = 0x0004;
/// `F_SEAL_WRITE`.
pub const SEAL_WRITE: u32 = 0x0008;
/// `F_SEAL_FUTURE_WRITE` (Linux 5.1+).
pub const SEAL_FUTURE_WRITE: u32 = 0x0010;

/// Whether `seals` (as [`MemoryHeapBase::seals`] reports them) forbid a writable mapping.
pub(crate) const fn seals_forbid_writing(seals: u32) -> bool {
    seals & (SEAL_WRITE | SEAL_FUTURE_WRITE) != 0
}

#[cfg(target_os = "macos")]
static HEAP_COUNTER: AtomicU32 = AtomicU32::new(0);

fn page_size() -> usize {
    rustix::param::page_size()
}

/// Region for `size` data bytes and whether huge pages fill it: whole huge pages from half of one.
#[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
fn contents_region(size: usize, huge_page: Option<usize>) -> (usize, bool) {
    let whole = huge_page
        .filter(|huge| *huge > 0 && size >= huge / 2)
        .and_then(|huge| size.checked_next_multiple_of(huge))
        // AOSP `readBlob` takes the region's size as an `int` and refuses one past it.
        .filter(|region| i32::try_from(*region).is_ok());
    whole.map_or((size, false), |region| (region, true))
}

fn round_up_to_page(size: usize) -> Option<usize> {
    let ps = page_size();
    size.checked_add(ps - 1).map(|s| s & !(ps - 1))
}

/// One shared mapping carved whole by `rsbinder_fmq::shm`, which unmaps it with the piece.
enum Mapping {
    Rw(shm::Bytes),
    Ro(shm::RoBytes),
}

impl Mapping {
    fn map(fd: &OwnedFd, len: usize, offset: usize, writable: bool) -> Result<Self> {
        // AOSP `MemoryHeapBase::mapfd` hands `offset` to `mmap`, which takes page-aligned ones.
        if offset % page_size() != 0 {
            return Err(StatusCode::BadValue);
        }
        let (fd, at, extent) = (fd.as_fd(), offset as u64, len as u64);
        Ok(if writable {
            Self::Rw(shm::Mapping::map(fd, at, extent)?.carve().bytes(0, len)?)
        } else {
            Self::Ro(shm::RoMapping::map(fd, at, extent)?.carve().bytes(0, len)?)
        })
    }

    /// Writable mapping of an empty region's first `len` bytes, every page backed, huge if granted.
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
    fn map_huge(fd: &OwnedFd, len: usize) -> Result<Self> {
        let mapping = shm::Mapping::map(fd.as_fd(), 0, len as u64)?;
        mapping.populate_huge_pages();
        Ok(Self::Rw(mapping.carve().bytes(0, len)?))
    }

    fn view(&self) -> SharedBytes<'_> {
        match self {
            Self::Rw(bytes) => SharedBytes::of(bytes),
            Self::Ro(bytes) => SharedBytes::of_ro(bytes),
        }
    }

    fn as_ptr(&self) -> *mut u8 {
        match self {
            Self::Rw(bytes) => bytes.as_ptr(),
            Self::Ro(bytes) => bytes.as_ptr().cast_mut(),
        }
    }
}

/// Shared state behind both heap types.
struct HeapInner {
    fd: OwnedFd,
    /// macOS owner only: `O_RDONLY` handle on the same object, exported once peers are RO.
    ro_fd: Option<OwnedFd>,
    /// Export `ro_fd` (macOS); set by `FLAG_READ_ONLY` or a later `seal_future_write`.
    export_ro: AtomicBool,
    map: Option<Mapping>,
    size: usize,
    offset: usize,
    flags: u32,
    writable: bool,
}

impl HeapInner {
    fn mapping(&self) -> Result<&Mapping> {
        self.map.as_ref().ok_or(StatusCode::InvalidOperation)
    }

    fn read_at(&self, off: usize, dst: &mut [u8]) -> Result<()> {
        self.mapping()?.view().copy_to(off, dst)
    }

    fn write_at(&self, off: usize, src: &[u8]) -> Result<()> {
        if !self.writable {
            return Err(StatusCode::PermissionDenied);
        }
        match self.mapping()? {
            Mapping::Rw(bytes) => {
                check_range(bytes.len(), off, src.len())?;
                bytes.store(off, src);
                Ok(())
            }
            Mapping::Ro(_) => Err(StatusCode::PermissionDenied),
        }
    }

    fn base(&self) -> Option<SharedBytes<'_>> {
        self.map.as_ref().map(Mapping::view)
    }

    fn as_ptr(&self) -> Option<*mut u8> {
        self.map.as_ref().map(Mapping::as_ptr)
    }

    /// The fd peers receive: `ro_fd` when present and `export_ro` is set, else `fd`.
    fn export_fd(&self) -> &OwnedFd {
        match &self.ro_fd {
            Some(ro) if self.export_ro.load(Ordering::Relaxed) => ro,
            _ => &self.fd,
        }
    }

    fn to_parcel_fd(&self) -> Result<ParcelFileDescriptor> {
        Ok(ParcelFileDescriptor::new(self.export_fd().try_clone()?))
    }

    fn seals(&self) -> Option<u32> {
        backend::get_seals(self.export_fd())
    }

    /// See `MemoryHeapBase::seal_future_write`; maps `F_SEAL_SEAL`'s EPERM to `InvalidOperation`.
    fn seal_future_write(&self) -> Result<()> {
        backend::seal_future_write(&self.fd, self.ro_fd.as_ref()).map_err(|e| {
            if e == StatusCode::PermissionDenied {
                StatusCode::InvalidOperation
            } else {
                e
            }
        })?;
        self.export_ro.store(true, Ordering::Relaxed);
        Ok(())
    }

    /// AOSP `getHeapID()`: the fd on the wire, i.e. the exported (possibly read-only) handle.
    fn impl_heap_id(&self) -> i32 {
        use std::os::fd::AsRawFd;
        self.export_fd().as_raw_fd()
    }
}

// --- Platform backends -----------------------------------------------

/// Backend allocation: the owner's fd plus, on macOS, an `O_RDONLY` fd on the same object.
struct Created {
    fd: OwnedFd,
    ro_fd: Option<OwnedFd>,
}

#[cfg(any(target_os = "linux", target_os = "android"))]
mod backend {
    use super::*;
    use shm::Seals;

    pub(super) fn create(name: &str, size: usize) -> Result<Created> {
        let fd = shm::create(size as u64, &shm::CreateOptions::new(name))?;
        Ok(Created { fd, ro_fd: None })
    }

    pub(super) fn seal_future_write(fd: &OwnedFd, _ro: Option<&OwnedFd>) -> Result<()> {
        shm::add_seals(fd.as_fd(), Seals::FUTURE_WRITE)?;
        Ok(())
    }

    /// Size of a shared-memory huge page, read once from sysfs; `None` if not granted or unread.
    pub(super) fn huge_page_size() -> Option<usize> {
        static SIZE: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
        *SIZE.get_or_init(|| {
            const DIR: &str = "/sys/kernel/mm/transparent_hugepage";
            let enabled = std::fs::read_to_string(format!("{DIR}/shmem_enabled")).ok()?;
            let size = std::fs::read_to_string(format!("{DIR}/hpage_pmd_size")).ok()?;
            huge_pages_granted(&enabled).then(|| size.trim().parse().ok())?
        })
    }

    /// Whether `shmem_enabled`'s bracketed choice grants `MADV_HUGEPAGE`: all but `never`, `deny`.
    pub(super) fn huge_pages_granted(shmem_enabled: &str) -> bool {
        let chosen = shmem_enabled
            .split_whitespace()
            .find_map(|word| word.strip_prefix('[')?.strip_suffix(']'));
        matches!(chosen, Some(choice) if choice != "never" && choice != "deny")
    }

    pub(super) use super::memfd_io::{read_exact_at, write_all};

    /// AOSP `MemoryHeapBase` seal set; run *after* the owner mapping, which FUTURE_WRITE blocks.
    pub(super) fn seal(fd: &OwnedFd, flags: u32) -> Result<()> {
        let mut seals = Seals::GROW | Seals::SHRINK;
        if flags & FLAG_READ_ONLY != 0 {
            seals |= Seals::FUTURE_WRITE;
        }
        if flags & FLAG_MEMFD_ALLOW_SEALING == 0 {
            seals |= Seals::SEAL;
        }
        match shm::add_seals(fd.as_fd(), seals) {
            Ok(()) => Ok(()),
            // Pre-5.1 kernel lacks FUTURE_WRITE: apply the rest; `seals()` shows the gap.
            Err(e) if shm::seal_unsupported(seals, &e) => {
                log::warn!("memfd F_SEAL_FUTURE_WRITE unsupported by this kernel; read-only heap is not write-sealed");
                shm::add_seals(fd.as_fd(), seals.difference(Seals::FUTURE_WRITE))?;
                Ok(())
            }
            Err(e) => Err(e.into()),
        }
    }

    /// [`seal`] for a region `with_contents` filled through `pwrite(2)`, which no mapping holds.
    pub(super) fn seal_contents(fd: &OwnedFd, flags: u32) -> Result<()> {
        seal(fd, flags)
    }

    pub(super) fn get_seals(fd: &OwnedFd) -> Option<u32> {
        shm::seals(fd.as_fd()).ok().map(Seals::bits)
    }
}

/// `pwrite(2)` and `pread(2)` of a whole buffer, for the memfd backends.
#[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
mod memfd_io {
    use super::*;

    /// `pwrite(2)` of all of `data` from offset 0, the fd position unmoved; runs before the seals.
    pub(super) fn write_all(fd: &OwnedFd, mut data: &[u8]) -> Result<()> {
        use rustix::io::Errno;
        let mut offset = 0u64;
        while !data.is_empty() {
            match rustix::io::pwrite(fd, data, offset) {
                Ok(0) => return Err(crate::error::errno_status(Errno::IO)),
                Ok(n) => {
                    data = data.get(n..).unwrap_or_default();
                    offset += n as u64;
                }
                Err(Errno::INTR) => {}
                Err(e) => return Err(crate::error::errno_status(e)),
            }
        }
        Ok(())
    }

    /// `pread(2)` of all of `dst` from `offset`; a region that ends first is `BadValue`.
    pub(super) fn read_exact_at(fd: &OwnedFd, mut offset: u64, mut dst: &mut [u8]) -> Result<()> {
        use rustix::io::Errno;
        while !dst.is_empty() {
            match rustix::io::pread(fd, &mut *dst, offset) {
                Ok(0) => return Err(StatusCode::BadValue),
                Ok(n) => {
                    dst = dst.get_mut(n..).unwrap_or_default();
                    offset += n as u64;
                }
                Err(Errno::INTR) => {}
                Err(e) => return Err(crate::error::errno_status(e)),
            }
        }
        Ok(())
    }
}

/// FreeBSD: a memfd, and for read-only peers a capsicum-limited duplicate (macOS: `O_RDONLY`).
#[cfg(target_os = "freebsd")]
mod backend {
    use super::*;
    use shm::Seals;

    pub(super) use super::memfd_io::{read_exact_at, write_all};

    /// The owner's fd and the read-only duplicate made at once, before any mapping or seal.
    pub(super) fn create(name: &str, size: usize) -> Result<Created> {
        let fd = shm::create(size as u64, &shm::CreateOptions::new(name))?;
        // A kernel without capsicum has no read-only fd to give: refuse, never export `fd` instead.
        let ro = shm::share_read_only(fd.try_clone()?, Seals::empty())?;
        Ok(Created {
            fd,
            ro_fd: Some(ro),
        })
    }

    /// No shared memory huge pages are asked for on this target.
    pub(super) fn huge_page_size() -> Option<usize> {
        None
    }

    /// `GROW | SHRINK`, `SEAL` unless [`FLAG_MEMFD_ALLOW_SEALING`]; read-only is the exported fd.
    pub(super) fn seal(fd: &OwnedFd, flags: u32) -> Result<()> {
        let mut seals = Seals::GROW | Seals::SHRINK;
        if flags & FLAG_MEMFD_ALLOW_SEALING == 0 {
            seals |= Seals::SEAL;
        }
        shm::add_seals(fd.as_fd(), seals)?;
        Ok(())
    }

    /// [`seal`], plus `F_SEAL_WRITE` for a read-only region, which no mapping holds yet.
    pub(super) fn seal_contents(fd: &OwnedFd, flags: u32) -> Result<()> {
        if flags & FLAG_READ_ONLY != 0 {
            shm::add_seals(fd.as_fd(), Seals::WRITE)?;
        }
        seal(fd, flags)
    }

    /// Owner switches export to the read-only fd; a received fd passes only if already refused.
    pub(super) fn seal_future_write(fd: &OwnedFd, ro: Option<&OwnedFd>) -> Result<()> {
        if ro.is_some() || shm::write_refused(fd.as_fd()) {
            Ok(())
        } else {
            Err(StatusCode::InvalidOperation)
        }
    }

    /// `F_GET_SEALS`, plus `SEAL_FUTURE_WRITE` for an fd whose rights refuse a writable mapping.
    pub(super) fn get_seals(fd: &OwnedFd) -> Option<u32> {
        let mut seals = shm::seals(fd.as_fd()).ok()?.bits();
        if !seals_forbid_writing(seals) && shm::write_refused(fd.as_fd()) {
            seals |= SEAL_FUTURE_WRITE;
        }
        Some(seals)
    }
}

#[cfg(target_os = "macos")]
mod backend {
    use super::*;
    use rustix::fs::Mode;
    use rustix::shm::OFlags;

    /// Opens the object `O_RDWR` (owner) and `O_RDONLY` (read-only peers), then unlinks it.
    pub(super) fn create(name: &str, size: usize) -> Result<Created> {
        // PSHMNAMLEN = 31 on darwin; an ASCII-only tag keeps truncate(31) on a char boundary.
        let pid = rustix::process::getpid().as_raw_nonzero().get();
        let tag: String = name.chars().filter(char::is_ascii_alphanumeric).collect();
        let mut last = StatusCode::Unknown;
        for _ in 0..3 {
            let ctr = HEAP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let mut shm_name = format!("/rsb{pid}-{ctr}-{tag}");
            shm_name.truncate(31);
            let fd = match rustix::shm::open(
                shm_name.as_str(),
                OFlags::CREATE | OFlags::EXCL | OFlags::RDWR,
                Mode::RUSR | Mode::WUSR,
            ) {
                Ok(fd) => fd,
                Err(rustix::io::Errno::EXIST) => {
                    last = StatusCode::AlreadyExists;
                    continue;
                }
                Err(e) => return Err(crate::error::errno_status(e)),
            };
            // RO re-open before unlink; EXCL above keeps the name ours for that window.
            let ro = rustix::shm::open(shm_name.as_str(), OFlags::RDONLY, Mode::empty());
            let _ = rustix::shm::unlink(shm_name.as_str());
            let ro = ro.map_err(crate::error::errno_status)?;
            // The one and only size set the kernel allows on this object.
            rustix::fs::ftruncate(&fd, size as u64).map_err(crate::error::errno_status)?;
            return Ok(Created {
                fd,
                ro_fd: Some(ro),
            });
        }
        Err(last)
    }

    /// No-op: the kernel fixes size after the one `ftruncate`; read-only export is per fd.
    pub(super) fn seal(_fd: &OwnedFd, _flags: u32) -> Result<()> {
        Ok(())
    }

    /// Owner switches export to `O_RDONLY`; a received fd passes only if already read-only.
    pub(super) fn seal_future_write(fd: &OwnedFd, ro: Option<&OwnedFd>) -> Result<()> {
        if ro.is_some() || is_read_only_fd(fd) {
            Ok(())
        } else {
            Err(StatusCode::InvalidOperation)
        }
    }

    /// `O_ACCMODE == O_RDONLY` — the darwin equivalent of a write seal.
    pub(super) fn is_read_only_fd<F: AsFd>(fd: F) -> bool {
        use rustix::fs::OFlags;
        rustix::fs::fcntl_getfl(fd)
            .map(|fl| fl & OFlags::ACCMODE == OFlags::RDONLY)
            .unwrap_or(false)
    }

    /// Darwin-synthesized protections (plan 4-7b §1); shm objects only, see module doc `seals()`.
    pub(super) fn get_seals(fd: &OwnedFd) -> Option<u32> {
        let st = rustix::fs::fstat(fd).ok()?;
        if u32::from(st.st_mode) & u32::from(libc::S_IFMT) != 0 {
            return None;
        }
        let mut seals = SEAL_SHRINK | SEAL_GROW;
        if is_read_only_fd(fd) {
            seals |= SEAL_FUTURE_WRITE;
        }
        Some(seals)
    }
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "freebsd",
    target_os = "macos"
)))]
mod backend {
    use super::*;

    pub(super) fn create(_name: &str, _size: usize) -> Result<Created> {
        Err(StatusCode::InvalidOperation)
    }
    pub(super) fn seal(_fd: &OwnedFd, _flags: u32) -> Result<()> {
        Err(StatusCode::InvalidOperation)
    }
    pub(super) fn seal_future_write(_fd: &OwnedFd, _ro: Option<&OwnedFd>) -> Result<()> {
        Err(StatusCode::InvalidOperation)
    }
    pub(super) fn get_seals(_fd: &OwnedFd) -> Option<u32> {
        None
    }
}

/// What [`MappedHeap::from_fd`] requires of a received fd before it maps `size` bytes at `offset`.
pub(crate) fn check_extent(fd: &OwnedFd, size: usize, offset: usize) -> Result<()> {
    if size == 0 || offset % page_size() != 0 {
        return Err(StatusCode::BadValue);
    }
    let end = offset.checked_add(size).ok_or(StatusCode::BadValue)?;
    let st_size = rustix::fs::fstat(fd)
        .map_err(crate::error::errno_status)?
        .st_size;
    if st_size <= 0 {
        if !super::shared::is_ashmem_fd(fd.as_fd()) {
            log::error!("shared memory fd has no backing size and is not ashmem");
            return Err(StatusCode::BadValue);
        }
        // ashmem `mmap` ignores the offset; a range past the region SIGBUSes on first touch.
        if end > super::shared::region_size(fd.as_fd())? {
            return Err(StatusCode::BadValue);
        }
    } else if (end as u64) > st_size as u64 {
        return Err(StatusCode::BadValue);
    }
    Ok(())
}

/// Copies a memfd's first `dst.len()` bytes out with `pread(2)`, which takes none of the page
/// faults a copy through a mapping does. `Ok(false)`, with `dst` as it was, where that is not
/// available: an fd that is not a memfd (ashmem), and every target but Linux, Android and
/// FreeBSD.
pub(crate) fn read_memfd(fd: &OwnedFd, dst: &mut [u8]) -> Result<bool> {
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
    if backend::get_seals(fd).is_some() {
        backend::read_exact_at(fd, 0, dst)?;
        return Ok(true);
    }
    #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "freebsd")))]
    let _ = (fd, dst);
    Ok(false)
}

/// `SEAL_*` protections of a bare fd before any mapping (fd form of [`MappedHeap::seals`]).
pub(crate) fn fd_seals(fd: &OwnedFd) -> Option<u32> {
    backend::get_seals(fd)
}

/// Whether this build has a shared-memory backing store at all.
pub const fn is_supported() -> bool {
    cfg!(any(
        target_os = "linux",
        target_os = "android",
        target_os = "freebsd",
        target_os = "macos"
    ))
}

// --- MemoryHeapBase: owner side --------------------------------------

/// Owner-side heap: AOSP `MemoryHeapBase` (anonymous / `FORCE_MEMFD`
/// constructor). See the [module doc](crate::shared_memory#heaps) for the
/// per-target backing store and the aliasing contract.
///
/// `size` is rounded up to a whole number of pages, as in AOSP. The
/// owner's own mapping is always writable, even with [`FLAG_READ_ONLY`]
/// — that flag restricts *receivers* (and, on Linux/Android with a 5.1+
/// kernel, any future mapping via `F_SEAL_FUTURE_WRITE`).
pub struct MemoryHeapBase(HeapInner);

impl std::fmt::Debug for MemoryHeapBase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemoryHeapBase")
            .field("fd", &self.0.impl_heap_id())
            .field("size", &self.0.size)
            .field("flags", &format_args!("{:#x}", self.0.flags))
            .field("mapped", &self.0.map.is_some())
            .finish()
    }
}

impl MemoryHeapBase {
    /// Allocate a `size`-byte (page-rounded) shared region named
    /// `"MemoryHeapBase"` (the AOSP default name).
    ///
    /// Errors: `BadValue` for `size == 0` or overflow; `InvalidOperation`
    /// on targets with no backing store (see [`is_supported`]); the
    /// mapped OS error otherwise.
    pub fn new(size: usize, flags: u32) -> Result<Self> {
        Self::new_named(size, flags, "MemoryHeapBase")
    }

    /// [`new`](Self::new) with an explicit debug name (shows up in
    /// `/proc/<pid>/fd` as `/memfd:<name>` on Linux).
    pub fn new_named(size: usize, flags: u32, name: &str) -> Result<Self> {
        if size == 0 {
            return Err(StatusCode::BadValue);
        }
        let size = round_up_to_page(size).ok_or(StatusCode::BadValue)?;
        let Created { fd, ro_fd } = backend::create(name, size)?;
        let map = if flags & FLAG_DONT_MAP_LOCALLY == 0 {
            Some(Mapping::map(&fd, size, 0, true)?)
        } else {
            None
        };
        backend::seal(&fd, flags)?;
        Ok(Self(HeapInner {
            fd,
            ro_fd,
            export_ro: AtomicBool::new(flags & FLAG_READ_ONLY != 0),
            map,
            size,
            offset: 0,
            flags,
            writable: true,
        }))
    }

    /// A region that holds `data`, sealed per `flags`: what `Parcel::write_blob` sends.
    ///
    /// Linux and Android fill it with `pwrite(2)` before the seals and leave it unmapped
    /// ([`FLAG_DONT_MAP_LOCALLY`]): a copy through a new mapping takes a page fault for every
    /// page of the region, and a region the kernel cannot back kills the process with `SIGBUS`
    /// where `pwrite(2)` returns the error.
    ///
    /// Data of half a huge page or more, where the system gives shared memory huge pages
    /// (`backend::huge_page_size`), goes to a region of whole huge pages filled through a
    /// mapping advised `MADV_HUGEPAGE` instead ([`contents_region`]): `pwrite(2)` gets small
    /// pages whatever the advice, and a huge page is one allocation, one fault and one release
    /// where its small pages are 512 of each. That mapping takes the `SIGBUS`, and the region
    /// is up to twice the data. Whole huge pages that pass `i32::MAX` bytes are not used: AOSP
    /// `readBlob` takes the region's size as an `int`.
    ///
    /// FreeBSD takes the `pwrite(2)` path always (no huge pages are asked for), and a
    /// [`FLAG_READ_ONLY`] region gets `F_SEAL_WRITE`, which the kernel takes because no mapping
    /// holds the region yet: there the file refuses a writable mapping to every fd, as
    /// `F_SEAL_FUTURE_WRITE` does on Linux.
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
    pub(crate) fn with_contents(data: &[u8], flags: u32, name: &str) -> Result<Self> {
        if data.is_empty() {
            return Err(StatusCode::BadValue);
        }
        let size = round_up_to_page(data.len()).ok_or(StatusCode::BadValue)?;
        let (size, huge) = contents_region(size, backend::huge_page_size());
        let Created { fd, ro_fd } = backend::create(name, size)?;
        let map = if huge {
            let map = Mapping::map_huge(&fd, size)?;
            if let Mapping::Rw(bytes) = &map {
                bytes.store(0, data);
            }
            Some(map)
        } else {
            backend::write_all(&fd, data)?;
            None
        };
        if huge {
            backend::seal(&fd, flags)?;
        } else {
            backend::seal_contents(&fd, flags)?;
        }
        Ok(Self(HeapInner {
            fd,
            ro_fd,
            export_ro: AtomicBool::new(flags & FLAG_READ_ONLY != 0),
            map,
            size,
            offset: 0,
            flags: if huge {
                flags
            } else {
                flags | FLAG_DONT_MAP_LOCALLY
            },
            writable: true,
        }))
    }

    /// A region that holds `data`, sealed per `flags`: what `Parcel::write_blob` sends.
    #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "freebsd")))]
    pub(crate) fn with_contents(data: &[u8], flags: u32, name: &str) -> Result<Self> {
        let heap = Self::new_named(data.len(), flags, name)?;
        heap.write_at(0, data)?;
        Ok(heap)
    }

    /// Raw base pointer of the local mapping (`None` with
    /// [`FLAG_DONT_MAP_LOCALLY`]). AOSP `unsecurePointer()` equivalent —
    /// the caller owns all synchronisation with other mappers.
    pub fn as_ptr(&self) -> Option<*mut u8> {
        self.0.as_ptr()
    }

    /// Copy `dst.len()` bytes out of the region starting at `off`.
    /// `BadValue` if the range is out of bounds, `InvalidOperation` if
    /// the heap is not mapped locally.
    pub fn read_at(&self, off: usize, dst: &mut [u8]) -> Result<()> {
        self.0.read_at(off, dst)
    }

    /// Copy `src` into the region at `off`. Same errors as
    /// [`read_at`](Self::read_at).
    pub fn write_at(&self, off: usize, src: &[u8]) -> Result<()> {
        self.0.write_at(off, src)
    }

    /// Effective protections (`SEAL_*` bits) of the fd this heap
    /// exports; `None` only if the query fails. Linux/Android read
    /// `F_GET_SEALS`; macOS synthesizes them (see the module doc, "Heaps").
    pub fn seals(&self) -> Option<u32> {
        self.0.seals()
    }

    /// Make every mapping created from fds exported **after** this
    /// call read-only (`F_SEAL_FUTURE_WRITE` on Linux/Android; the
    /// `O_RDONLY` handle on macOS). The owner's own mapping stays
    /// writable.
    ///
    /// **Linux/Android**: only possible for a heap created with
    /// [`FLAG_MEMFD_ALLOW_SEALING`]. Every other heap is created with
    /// `F_SEAL_SEAL` (AOSP `MemoryHeapBase` does the same), after which
    /// the kernel refuses further seals — this then returns
    /// `InvalidOperation`. Decide at construction: `FLAG_READ_ONLY` for
    /// a heap peers must never write, `FLAG_MEMFD_ALLOW_SEALING` for one
    /// that should be sealable later.
    ///
    /// **macOS**: always succeeds, but cannot revoke an `O_RDWR` fd that
    /// was already handed out — create the heap with [`FLAG_READ_ONLY`]
    /// when peers must never write.
    pub fn seal_future_write(&self) -> Result<()> {
        self.0.seal_future_write()
    }

    /// `dup` the heap fd (`F_DUPFD_CLOEXEC`) into a parcelable handle —
    /// the read-only handle when the heap is read-only for peers. The
    /// heap keeps its own fd; the returned one can be written to a
    /// parcel and is closed by the receiver.
    pub fn to_parcel_fd(&self) -> Result<ParcelFileDescriptor> {
        self.0.to_parcel_fd()
    }
}

/// The fd peers receive (see [`MemoryHeapBase::to_parcel_fd`]) — on
/// macOS the `O_RDONLY` handle for a read-only heap, never the owner's
/// writable one.
impl AsFd for MemoryHeapBase {
    fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        self.0.export_fd().as_fd()
    }
}

impl IMemoryHeap for MemoryHeapBase {
    fn heap_fd(&self) -> Option<std::os::fd::BorrowedFd<'_>> {
        Some(self.0.export_fd().as_fd())
    }
    fn size(&self) -> usize {
        self.0.size
    }
    fn flags(&self) -> u32 {
        self.0.flags
    }
    fn offset(&self) -> usize {
        self.0.offset
    }
    fn base(&self) -> Option<SharedBytes<'_>> {
        self.0.base()
    }
}

// --- MappedHeap: receiver side ---------------------------------------

/// Receiver-side heap: an fd that arrived through a parcel, mapped with
/// the wire geometry. AOSP `BpMemoryHeap::assertReallyMapped()`
/// equivalent (minus the transaction, which lives in the wire layer).
///
/// The mapping is `PROT_READ` when [`FLAG_READ_ONLY`] is set, else
/// read/write — the flag is taken at face value, as AOSP does. Use
/// [`from_fd_strict`](Self::from_fd_strict) to additionally require the
/// sender to have write-sealed a read-only fd.
pub struct MappedHeap(HeapInner);

impl std::fmt::Debug for MappedHeap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MappedHeap")
            .field("fd", &self.0.impl_heap_id())
            .field("size", &self.0.size)
            .field("offset", &self.0.offset)
            .field("flags", &format_args!("{:#x}", self.0.flags))
            .finish()
    }
}

impl MappedHeap {
    /// Map `size` bytes at `offset` of `fd`. `offset` must be
    /// page-aligned and `size` non-zero (`BadValue` otherwise). The range
    /// must fit inside the fd's `st_size`; the one fd kind that reports
    /// `0` yet backs a region — a legacy `/dev/ashmem` fd — is measured
    /// with `ASHMEM_GET_SIZE` instead, only after it is verified to *be*
    /// ashmem, and the range must fit that size. Any other zero-length
    /// fd (a memfd the sender never `ftruncate`d, say) is refused
    /// because an `st_size` of `0` on a non-ashmem fd carries no usable
    /// size information.
    ///
    /// That check is not a shrink defence — a non-zero fd the peer
    /// `ftruncate`s after this call still `SIGBUS`es on the next access.
    /// [`from_fd_strict`](Self::from_fd_strict) is the opt-in that
    /// demands the sender sealed against it.
    ///
    /// Two ranges that pass those checks are `BadValue` as well, refused by
    /// `rsbinder_fmq::shm::Mapping` before any `mmap`: one of more than
    /// `isize::MAX` bytes, which only a 32-bit target can be asked for, and
    /// on Linux and Android one on an fd the kernel reports as a hugetlbfs
    /// file (a memfd created `MFD_HUGETLB`). The kernel maps such a file in
    /// whole huge pages and refuses the `munmap` of the length asked for,
    /// so the mapping could not be released when the heap is dropped.
    ///
    /// This constructor works on every unix target, including the ones
    /// with no backing store of their own (the `other` row of the table
    /// in this module's docs): it only needs `fstat` and `mmap`, never
    /// the backend. There [`is_supported`] is `false` and
    /// [`from_fd_strict`](Self::from_fd_strict) returns
    /// `InvalidOperation` because the fd's seals cannot be read, while
    /// this call still maps.
    pub fn from_fd(fd: OwnedFd, size: usize, offset: usize, flags: u32) -> Result<Self> {
        check_extent(&fd, size, offset)?;
        let writable = flags & FLAG_READ_ONLY == 0;
        let map = Mapping::map(&fd, size, offset, writable)?;
        Ok(Self(HeapInner {
            fd,
            ro_fd: None,
            export_ro: AtomicBool::new(false),
            map: Some(map),
            size,
            offset,
            flags,
            writable,
        }))
    }

    /// [`from_fd`](Self::from_fd) plus protection verification: the fd
    /// must be shrink-protected, and a [`FLAG_READ_ONLY`] heap must
    /// also be write-protected (`F_SEAL_WRITE` / `F_SEAL_FUTURE_WRITE`
    /// on Linux/Android, an `O_RDONLY` fd on macOS).
    ///
    /// The error says which of the two questions failed. `BadValue`: the
    /// protections were read and do not back the sender's claims.
    /// `InvalidOperation`: they could not be read — `F_GET_SEALS` fails
    /// on Linux/Android, the fd is not a POSIX shm object on macOS, or
    /// the target has no backing store. Which one a given kind of fd
    /// lands on is the kernel's answer, not this function's: a tmpfs file
    /// does answer `F_GET_SEALS` and so reaches `BadValue`.
    ///
    /// Android's legacy `/dev/ashmem` fd is `InvalidOperation`: it
    /// answers `F_GET_SEALS` with `EINVAL` even though an ashmem region
    /// is in fact unresizable once mapped. A receiver that must accept an
    /// ashmem sender takes [`from_fd`](Self::from_fd) and checks
    /// `ASHMEM_GET_PROT_MASK` itself.
    pub fn from_fd_strict(fd: OwnedFd, size: usize, offset: usize, flags: u32) -> Result<Self> {
        let seals = backend::get_seals(&fd).ok_or(StatusCode::InvalidOperation)?;
        if seals & SEAL_SHRINK == 0 {
            return Err(StatusCode::BadValue);
        }
        if flags & FLAG_READ_ONLY != 0 && !seals_forbid_writing(seals) {
            return Err(StatusCode::BadValue);
        }
        Self::from_fd(fd, size, offset, flags)
    }

    /// Consume a parcel-received fd. See [`from_fd`](Self::from_fd).
    pub fn from_parcel_fd(
        pfd: ParcelFileDescriptor,
        size: usize,
        offset: usize,
        flags: u32,
    ) -> Result<Self> {
        Self::from_fd(OwnedFd::from(pfd), size, offset, flags)
    }

    /// Raw base pointer of the mapping. See [`MemoryHeapBase::as_ptr`].
    pub fn as_ptr(&self) -> Option<*mut u8> {
        self.0.as_ptr()
    }

    /// See [`MemoryHeapBase::read_at`].
    pub fn read_at(&self, off: usize, dst: &mut [u8]) -> Result<()> {
        self.0.read_at(off, dst)
    }

    /// See [`MemoryHeapBase::write_at`]. `PermissionDenied` on a
    /// [`FLAG_READ_ONLY`] heap.
    pub fn write_at(&self, off: usize, src: &[u8]) -> Result<()> {
        self.0.write_at(off, src)
    }

    /// See [`MemoryHeapBase::seals`].
    pub fn seals(&self) -> Option<u32> {
        self.0.seals()
    }

    /// See [`MemoryHeapBase::seal_future_write`]: `InvalidOperation` on a
    /// Linux/Android fd sealed with `F_SEAL_SEAL` (every heap not created
    /// with [`FLAG_MEMFD_ALLOW_SEALING`]), and on macOS for any received
    /// fd, which cannot be re-opened read-only.
    pub fn seal_future_write(&self) -> Result<()> {
        self.0.seal_future_write()
    }

    /// See [`MemoryHeapBase::to_parcel_fd`].
    pub fn to_parcel_fd(&self) -> Result<ParcelFileDescriptor> {
        self.0.to_parcel_fd()
    }
}

/// The fd peers receive (see [`MappedHeap::to_parcel_fd`]).
impl AsFd for MappedHeap {
    fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        self.0.export_fd().as_fd()
    }
}

impl IMemoryHeap for MappedHeap {
    fn heap_fd(&self) -> Option<std::os::fd::BorrowedFd<'_>> {
        Some(self.0.export_fd().as_fd())
    }
    fn size(&self) -> usize {
        self.0.size
    }
    fn flags(&self) -> u32 {
        self.0.flags
    }
    fn offset(&self) -> usize {
        self.0.offset
    }
    fn base(&self) -> Option<SharedBytes<'_>> {
        self.0.base()
    }
}

#[cfg(all(
    test,
    any(
        target_os = "linux",
        target_os = "android",
        target_os = "freebsd",
        target_os = "macos"
    )
))]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;

    #[test]
    fn new_rounds_size_up_to_page_and_maps() {
        let h = MemoryHeapBase::new(100, 0).unwrap();
        assert_eq!(h.size(), page_size());
        assert_eq!(h.offset(), 0);
        assert!(h.as_ptr().is_some());
        assert_eq!(h.base().unwrap().len(), page_size());
        assert!(h.heap_id() >= 0);
    }

    #[test]
    fn zero_size_is_bad_value() {
        assert_eq!(MemoryHeapBase::new(0, 0).unwrap_err(), StatusCode::BadValue);
    }

    #[test]
    fn dont_map_locally_skips_mapping() {
        let h = MemoryHeapBase::new(4096, FLAG_DONT_MAP_LOCALLY).unwrap();
        assert!(h.as_ptr().is_none());
        assert!(h.base().is_none());
        assert_eq!(
            h.read_at(0, &mut [0u8; 4]).unwrap_err(),
            StatusCode::InvalidOperation
        );
        assert_eq!(h.flags(), FLAG_DONT_MAP_LOCALLY);
    }

    #[test]
    fn write_then_read_roundtrip_and_bounds() {
        let h = MemoryHeapBase::new(1, 0).unwrap();
        let ps = page_size();
        h.write_at(10, b"hello").unwrap();
        let mut buf = [0u8; 5];
        h.read_at(10, &mut buf).unwrap();
        assert_eq!(&buf, b"hello");
        h.write_at(ps - 5, b"12345").unwrap();
        assert_eq!(
            h.write_at(ps - 4, b"12345").unwrap_err(),
            StatusCode::BadValue
        );
        assert_eq!(
            h.read_at(usize::MAX, &mut buf).unwrap_err(),
            StatusCode::BadValue
        );
        let base = h.base().unwrap();
        assert_eq!(base.slice(10, 5).unwrap().to_vec(), b"hello");
        assert_eq!(base.load(10), Some(b'h'));
        assert_eq!(base.load(ps), None);
        assert!(base.slice(ps - 1, 2).is_none());
        let mut two = [0u8; 2];
        assert_eq!(
            base.copy_to(ps - 1, &mut two).unwrap_err(),
            StatusCode::BadValue
        );
    }

    /// Intra-word, multi-word and odd-tail copies round-trip; partial-word stores spare neighbours.
    #[test]
    fn unaligned_copies_round_trip_and_preserve_neighbours() {
        let ps = page_size();
        let owner = MemoryHeapBase::new(ps, 0).unwrap();
        let odd = ps - 3;
        let rx = MappedHeap::from_parcel_fd(owner.to_parcel_fd().unwrap(), odd, 0, 0).unwrap();
        let pattern: Vec<u8> = (0..odd).map(|i| (i * 7 % 251) as u8).collect();
        rx.write_at(0, &pattern).unwrap();
        for (off, len) in [
            (0, 1),
            (3, 5),
            (5, 11),
            (7, 1),
            (odd - 20, 20),
            (odd - 1, 1),
            (0, odd),
        ] {
            let mut got = vec![0u8; len];
            rx.read_at(off, &mut got).unwrap();
            assert_eq!(got, &pattern[off..off + len], "off={off} len={len}");
            owner.read_at(off, &mut got).unwrap();
            assert_eq!(got, &pattern[off..off + len], "owner off={off} len={len}");
        }
        rx.write_at(9, b"xyz").unwrap();
        let mut word = [0u8; 16];
        rx.read_at(8, &mut word).unwrap();
        assert_eq!(&word[..1], &pattern[8..9]);
        assert_eq!(&word[1..4], b"xyz");
        assert_eq!(&word[4..], &pattern[12..24]);
        assert_eq!(rx.base().unwrap().len(), odd);
        assert_eq!(rx.base().unwrap().to_vec()[..8], pattern[..8]);
    }

    #[test]
    fn owner_of_read_only_heap_can_still_write() {
        let h = MemoryHeapBase::new(4096, FLAG_READ_ONLY).unwrap();
        h.write_at(0, b"owner").unwrap();
    }

    /// Leak check: 2048 heaps exhaust macOS's default `ulimit -n` (256) if `Drop` leaks the fd.
    #[test]
    fn drop_releases_fd_and_mapping() {
        for _ in 0..2048 {
            let h = MemoryHeapBase::new(1, 0).unwrap();
            let _rx =
                MappedHeap::from_parcel_fd(h.to_parcel_fd().unwrap(), h.size(), 0, 0).unwrap();
        }
    }

    #[test]
    fn dup_fd_maps_the_same_pages_in_process() {
        let ps = page_size();
        let owner = MemoryHeapBase::new(ps * 2, 0).unwrap();
        let pfd = owner.to_parcel_fd().unwrap();
        let rx = MappedHeap::from_parcel_fd(pfd, owner.size(), 0, owner.flags()).unwrap();
        owner.write_at(ps, b"shared-page").unwrap();
        let mut buf = [0u8; 11];
        rx.read_at(ps, &mut buf).unwrap();
        assert_eq!(&buf, b"shared-page");
        rx.write_at(0, b"back").unwrap();
        let mut back = [0u8; 4];
        owner.read_at(0, &mut back).unwrap();
        assert_eq!(&back, b"back");
    }

    /// A length that ends inside a page: the bytes arrive, and the rest of the page reads zero.
    #[test]
    fn with_contents_holds_the_data_under_the_seals_asked_for() {
        let ps = page_size();
        let data: Vec<u8> = (0..ps * 3 + 7).map(|i| (i % 251) as u8).collect();
        for flags in [0, FLAG_READ_ONLY] {
            let owner = MemoryHeapBase::with_contents(&data, flags, "test").unwrap();
            assert_eq!(owner.size(), ps * 4);
            let seals = owner.seals().unwrap();
            assert_ne!(seals & SEAL_SHRINK, 0);
            let rx_flags = flags & FLAG_READ_ONLY;
            let rx = MappedHeap::from_fd_strict(
                OwnedFd::from(owner.to_parcel_fd().unwrap()),
                owner.size(),
                0,
                rx_flags,
            )
            .unwrap();
            let mut got = vec![0xffu8; owner.size()];
            rx.read_at(0, &mut got).unwrap();
            assert_eq!(&got[..data.len()], &data[..]);
            assert!(got[data.len()..].iter().all(|b| *b == 0));
            // A read-only region refuses a writable mapping; a writable one takes it.
            let writable =
                MappedHeap::from_fd(OwnedFd::from(owner.to_parcel_fd().unwrap()), ps, 0, 0);
            assert_eq!(writable.is_ok(), flags == 0);
        }
        assert_eq!(
            MemoryHeapBase::with_contents(&[], 0, "test").err(),
            Some(StatusCode::BadValue)
        );
    }

    /// The bracketed word is the system's choice; only `never` and `deny` give no huge pages.
    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn shmem_enabled_grants_huge_pages_unless_never_or_deny() {
        for (text, granted) in [
            ("always within_size [advise] never deny force\n", true),
            ("[always] within_size advise never deny force\n", true),
            ("always [within_size] advise never deny force\n", true),
            ("always within_size advise never deny [force]\n", true),
            ("always within_size advise [never] deny force\n", false),
            ("always within_size advise never [deny] force\n", false),
            ("always within_size advise never deny force\n", false),
            ("", false),
        ] {
            assert_eq!(backend::huge_pages_granted(text), granted, "{text:?}");
        }
    }

    /// Whole huge pages from half of one on, the size asked below that or with no huge page.
    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn contents_region_is_whole_huge_pages_from_half_of_one() {
        const HUGE: usize = 2 << 20;
        for (size, region, huge) in [
            (4096, 4096, false),
            (HUGE / 2 - 4096, HUGE / 2 - 4096, false),
            (HUGE / 2, HUGE, true),
            (HUGE, HUGE, true),
            (HUGE + 4096, 2 * HUGE, true),
            (3 * HUGE, 3 * HUGE, true),
        ] {
            assert_eq!(contents_region(size, Some(HUGE)), (region, huge), "{size}");
            assert_eq!(contents_region(size, None), (size, false), "{size}");
        }
        // A region no `usize` holds stays the size asked, for the kernel to refuse.
        let past = usize::MAX - 4095;
        assert_eq!(contents_region(past, Some(HUGE)), (past, false));
        // So does one whose whole huge pages pass `i32::MAX`, the size an AOSP reader takes.
        let int_max = i32::MAX as usize + 1;
        let fits = int_max - 2 * HUGE + 4096;
        assert_eq!(contents_region(fits, Some(HUGE)), (int_max - HUGE, true));
        let over = int_max - HUGE + 4096;
        assert_eq!(contents_region(over, Some(HUGE)), (over, false));
        assert_eq!(contents_region(HUGE, Some(0)), (HUGE, false));
    }

    /// Data from half a huge page on holds whichever way this system fills its region.
    #[test]
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
    fn with_contents_holds_a_region_past_a_huge_page() {
        let system = backend::huge_page_size();
        // The lengths below scale with the huge page: 512 MiB on arm64 with 64 KiB pages.
        if system.is_some_and(|huge| huge > 4 << 20) {
            return;
        }
        let huge = system.unwrap_or(2 << 20);
        for len in [
            huge / 2 - 1,
            huge / 2,
            huge,
            huge + 1,
            huge * 2 + page_size() + 7,
        ] {
            let data: Vec<u8> = (0..len).map(|i| (i % 241) as u8).collect();
            let owner = MemoryHeapBase::with_contents(&data, FLAG_READ_ONLY, "test").unwrap();
            let (region, _) = contents_region(round_up_to_page(len).unwrap(), system);
            assert_eq!(owner.size(), region);
            let fd = OwnedFd::from(owner.to_parcel_fd().unwrap());
            // Every page is backed when the fd leaves: the peer's first read allocates nothing.
            // FreeBSD counts a memfd's `st_blocks` in pages, not in 512-byte units.
            let unit = if cfg!(target_os = "freebsd") {
                page_size()
            } else {
                512
            };
            let backed = rustix::fs::fstat(&fd).unwrap().st_blocks as usize * unit;
            assert!(backed >= owner.size(), "len {len}: {backed} backed");
            assert_eq!(rustix::fs::tell(&fd).unwrap(), 0);
            let mut got = vec![0u8; len];
            assert!(read_memfd(&fd, &mut got).unwrap());
            assert!(got == data, "len {len}");
            assert!(MappedHeap::from_fd(fd, len, 0, 0).is_err());
        }
    }

    /// `read_memfd` reads what a mapping reads, a later write included, and no fd but a memfd.
    #[test]
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
    fn read_memfd_reads_the_region_and_only_a_memfd() {
        let ps = page_size();
        let data: Vec<u8> = (0..ps * 3).map(|i| (i % 249) as u8).collect();
        let owner = MemoryHeapBase::with_contents(&data, 0, "test").unwrap();
        let fd = OwnedFd::from(owner.to_parcel_fd().unwrap());

        let mut got = vec![0u8; data.len() - 3];
        assert!(read_memfd(&fd, &mut got).unwrap());
        assert_eq!(&got[..], &data[..data.len() - 3]);
        // The fd's position, which the sender shares, is moved by neither the fill nor the read.
        assert_eq!(rustix::fs::tell(&fd).unwrap(), 0);

        let mapped = MappedHeap::from_fd(fd.try_clone().unwrap(), ps, 0, 0).unwrap();
        mapped.write_at(0, b"edit").unwrap();
        assert!(read_memfd(&fd, &mut got).unwrap());
        assert_eq!(&got[..4], b"edit");

        // Past the region's end there is nothing to read.
        let mut past = vec![0u8; ps * 3 + 1];
        assert_eq!(read_memfd(&fd, &mut past).err(), Some(StatusCode::BadValue));

        let (pipe, _write_end) = rustix::pipe::pipe().unwrap();
        let mut untouched = [9u8; 4];
        assert!(!read_memfd(&pipe, &mut untouched).unwrap());
        assert_eq!(untouched, [9u8; 4]);
    }

    #[test]
    fn receiver_honours_read_only_flag() {
        let owner = MemoryHeapBase::new(4096, FLAG_READ_ONLY).unwrap();
        owner.write_at(0, b"ro").unwrap();
        let rx = MappedHeap::from_parcel_fd(
            owner.to_parcel_fd().unwrap(),
            owner.size(),
            0,
            FLAG_READ_ONLY,
        )
        .unwrap();
        let mut b = [0u8; 2];
        rx.read_at(0, &mut b).unwrap();
        assert_eq!(&b, b"ro");
        assert_eq!(
            rx.write_at(0, b"xx").unwrap_err(),
            StatusCode::PermissionDenied
        );
    }

    #[test]
    fn from_fd_rejects_bad_geometry() {
        let owner = MemoryHeapBase::new(1, 0).unwrap();
        let ps = page_size();
        let fd = || OwnedFd::from(owner.to_parcel_fd().unwrap());
        assert_eq!(
            MappedHeap::from_fd(fd(), 0, 0, 0).unwrap_err(),
            StatusCode::BadValue
        );
        assert_eq!(
            MappedHeap::from_fd(fd(), ps, 1, 0).unwrap_err(),
            StatusCode::BadValue
        );
        // beyond st_size
        assert_eq!(
            MappedHeap::from_fd(fd(), ps * 2, 0, 0).unwrap_err(),
            StatusCode::BadValue
        );
        // second page offset is aligned but past the end
        assert_eq!(
            MappedHeap::from_fd(fd(), ps, ps, 0).unwrap_err(),
            StatusCode::BadValue
        );
    }

    #[test]
    fn to_parcel_fd_is_cloexec_and_independent() {
        let owner = MemoryHeapBase::new(4096, 0).unwrap();
        let pfd = owner.to_parcel_fd().unwrap();
        assert_ne!(pfd.as_raw_fd(), owner.heap_id());
        let flags = rustix::io::fcntl_getfd(pfd.as_ref()).unwrap();
        assert!(flags.contains(rustix::io::FdFlags::CLOEXEC));
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    mod linux {
        use super::*;

        // Linux half of the platform split; the macOS mirror test expects success.
        #[test]
        fn seal_future_write_needs_allow_sealing() {
            assert_eq!(
                MemoryHeapBase::new(4096, 0)
                    .unwrap()
                    .seal_future_write()
                    .unwrap_err(),
                StatusCode::InvalidOperation
            );
            let h = MemoryHeapBase::new(4096, FLAG_MEMFD_ALLOW_SEALING).unwrap();
            h.seal_future_write().unwrap();
            assert_ne!(h.seals().unwrap() & SEAL_FUTURE_WRITE, 0);
        }

        #[test]
        fn mapped_heap_reports_seal_seal_as_invalid_operation() {
            let h = MemoryHeapBase::new(4096, 0).unwrap();
            let rx = MappedHeap::from_parcel_fd(h.to_parcel_fd().unwrap(), h.size(), 0, 0).unwrap();
            assert_eq!(
                rx.seal_future_write().unwrap_err(),
                StatusCode::InvalidOperation
            );
            let h = MemoryHeapBase::new(4096, FLAG_MEMFD_ALLOW_SEALING).unwrap();
            let rx = MappedHeap::from_parcel_fd(h.to_parcel_fd().unwrap(), h.size(), 0, 0).unwrap();
            rx.seal_future_write().unwrap();
            assert_ne!(rx.seals().unwrap() & SEAL_FUTURE_WRITE, 0);
        }

        #[test]
        fn default_seals_are_grow_shrink_seal() {
            let h = MemoryHeapBase::new(4096, 0).unwrap();
            let s = h.seals().unwrap();
            assert_eq!(
                s & (SEAL_GROW | SEAL_SHRINK | SEAL_SEAL),
                SEAL_GROW | SEAL_SHRINK | SEAL_SEAL
            );
            assert_eq!(s & SEAL_FUTURE_WRITE, 0);
        }

        #[test]
        fn read_only_adds_future_write_and_allow_sealing_omits_seal() {
            let h = MemoryHeapBase::new(4096, FLAG_READ_ONLY | FLAG_MEMFD_ALLOW_SEALING).unwrap();
            let s = h.seals().unwrap();
            assert_ne!(s & SEAL_FUTURE_WRITE, 0);
            assert_eq!(s & SEAL_SEAL, 0);
        }

        #[test]
        fn sealed_fd_cannot_grow() {
            let h = MemoryHeapBase::new(1, 0).unwrap();
            assert!(rustix::fs::ftruncate(&h, (h.size() * 2) as u64).is_err());
        }

        #[test]
        fn strict_accepts_sealed_and_rejects_unsealed() {
            let h = MemoryHeapBase::new(4096, FLAG_READ_ONLY).unwrap();
            let fd = OwnedFd::from(h.to_parcel_fd().unwrap());
            MappedHeap::from_fd_strict(fd, h.size(), 0, FLAG_READ_ONLY).unwrap();

            // A plain memfd with no seals must be rejected.
            let ps = page_size();
            let raw =
                rustix::fs::memfd_create("unsealed", rustix::fs::MemfdFlags::CLOEXEC).unwrap();
            rustix::fs::ftruncate(&raw, ps as u64).unwrap();
            assert_eq!(
                MappedHeap::from_fd_strict(raw, ps, 0, 0).unwrap_err(),
                StatusCode::BadValue
            );

            // Shrink-sealed but not write-sealed: ok for RW, rejected for RO.
            let rw = MemoryHeapBase::new(4096, 0).unwrap();
            let fd = || OwnedFd::from(rw.to_parcel_fd().unwrap());
            MappedHeap::from_fd_strict(fd(), ps, 0, 0).unwrap();
            assert_eq!(
                MappedHeap::from_fd_strict(fd(), ps, 0, FLAG_READ_ONLY).unwrap_err(),
                StatusCode::BadValue
            );
        }

        #[test]
        fn future_write_seal_blocks_new_writable_mapping() {
            let h = MemoryHeapBase::new(4096, FLAG_READ_ONLY).unwrap();
            let fd = OwnedFd::from(h.to_parcel_fd().unwrap());
            // A receiver that lies about the flag is stopped by the kernel.
            assert!(MappedHeap::from_fd(fd, h.size(), 0, 0).is_err());
        }

        #[test]
        fn a_hugetlbfs_fd_is_refused() {
            use rustix::fs::{memfd_create, MemfdFlags};
            // One huge page of file: `from_fd` checks the range against `st_size` first.
            let Some(huge_page) = std::fs::read_to_string("/proc/meminfo")
                .ok()
                .and_then(|info| {
                    let line = info.lines().find(|l| l.starts_with("Hugepagesize:"))?;
                    line.split_whitespace().nth(1)?.parse::<u64>().ok()
                })
                .map(|kib| kib * 1024)
            else {
                return;
            };
            // No such fd to refuse on a kernel without hugetlbfs or without this huge page size.
            let Ok(fd) = memfd_create("huge", MemfdFlags::CLOEXEC | MemfdFlags::HUGETLB) else {
                return;
            };
            if rustix::fs::ftruncate(&fd, huge_page).is_err() || rustix::fs::fstatfs(&fd).is_err() {
                return;
            }
            for flags in [0, FLAG_READ_ONLY] {
                let fd = fd.try_clone().unwrap();
                assert_eq!(
                    MappedHeap::from_fd(fd, page_size(), 0, flags).unwrap_err(),
                    StatusCode::BadValue
                );
            }
        }
    }

    /// FreeBSD: kernel seals, and a read-only export that is an fd limited by capsicum rights.
    #[cfg(target_os = "freebsd")]
    mod freebsd {
        use super::*;

        #[test]
        fn default_seals_are_grow_shrink_seal() {
            let h = MemoryHeapBase::new(4096, 0).unwrap();
            assert_eq!(h.seals(), Some(SEAL_GROW | SEAL_SHRINK | SEAL_SEAL));
        }

        #[test]
        fn a_read_only_heap_exports_an_fd_that_maps_for_reading_only() {
            let h = MemoryHeapBase::new(4096, FLAG_READ_ONLY).unwrap();
            assert_ne!(h.seals().unwrap() & SEAL_FUTURE_WRITE, 0);
            h.write_at(0, b"ok").unwrap();
            let fd = OwnedFd::from(h.to_parcel_fd().unwrap());
            // A receiver that lies about the flag is stopped by the fd's rights.
            assert!(MappedHeap::from_fd(fd.try_clone().unwrap(), h.size(), 0, 0).is_err());
            assert!(rustix::io::pwrite(&fd, b"x", 0).is_err());
            let rx = MappedHeap::from_fd_strict(fd, h.size(), 0, FLAG_READ_ONLY).unwrap();
            let mut b = [0u8; 2];
            rx.read_at(0, &mut b).unwrap();
            assert_eq!(&b, b"ok");
        }

        #[test]
        fn seal_future_write_switches_the_export_and_a_receiver_cannot() {
            let h = MemoryHeapBase::new(4096, 0).unwrap();
            assert_eq!(h.seals().unwrap() & SEAL_FUTURE_WRITE, 0);
            h.seal_future_write().unwrap();
            assert_ne!(h.seals().unwrap() & SEAL_FUTURE_WRITE, 0);
            let rw = MemoryHeapBase::new(4096, 0).unwrap();
            let rx =
                MappedHeap::from_parcel_fd(rw.to_parcel_fd().unwrap(), rw.size(), 0, 0).unwrap();
            assert_eq!(
                rx.seal_future_write().unwrap_err(),
                StatusCode::InvalidOperation
            );
        }

        #[test]
        fn a_read_only_blob_is_write_sealed_on_the_file() {
            let data = vec![7u8; page_size() * 2];
            let h = MemoryHeapBase::with_contents(&data, FLAG_READ_ONLY, "blob").unwrap();
            let s = h.seals().unwrap();
            assert_ne!(s & SEAL_WRITE, 0, "{s:#x}");
            // The file's seal refuses the owner's own fd too.
            assert!(Mapping::map(&h.0.fd, h.size(), 0, true).is_err());
        }

        #[test]
        fn strict_rejects_an_fd_that_is_not_shrink_sealed() {
            let ps = page_size();
            let raw =
                rustix::fs::memfd_create("unsealed", rustix::fs::MemfdFlags::CLOEXEC).unwrap();
            rustix::fs::ftruncate(&raw, ps as u64).unwrap();
            assert_eq!(
                MappedHeap::from_fd_strict(raw, ps, 0, 0).unwrap_err(),
                StatusCode::BadValue
            );
            let rw = MemoryHeapBase::new(4096, 0).unwrap();
            let fd = || OwnedFd::from(rw.to_parcel_fd().unwrap());
            MappedHeap::from_fd_strict(fd(), ps, 0, 0).unwrap();
            assert_eq!(
                MappedHeap::from_fd_strict(fd(), ps, 0, FLAG_READ_ONLY).unwrap_err(),
                StatusCode::BadValue
            );
        }
    }

    /// macOS: seals synthesized from darwin semantics (fixed size, `O_RDONLY` read-only export).
    #[cfg(target_os = "macos")]
    mod macos {
        use super::*;

        #[test]
        fn seals_are_synthesized_from_fd_mode() {
            let rw = MemoryHeapBase::new(1, 0).unwrap();
            assert_eq!(rw.seals(), Some(SEAL_SHRINK | SEAL_GROW));
            let ro = MemoryHeapBase::new(1, FLAG_READ_ONLY).unwrap();
            assert_eq!(
                ro.seals(),
                Some(SEAL_SHRINK | SEAL_GROW | SEAL_FUTURE_WRITE)
            );
            // The exported fd is the O_RDONLY handle, not the owner's.
            let pfd = ro.to_parcel_fd().unwrap();
            let fl = rustix::fs::fcntl_getfl(pfd.as_ref()).unwrap();
            assert_eq!(fl & rustix::fs::OFlags::ACCMODE, rustix::fs::OFlags::RDONLY);
        }

        #[test]
        fn regular_file_is_not_shrink_protected() {
            let path = std::env::temp_dir().join(format!("rsb-shm-probe-{}", std::process::id()));
            let f = std::fs::File::options()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(&path)
                .unwrap();
            f.set_len(page_size() as u64).unwrap();
            let fd = OwnedFd::from(f);
            let probe = MappedHeap::from_fd(fd.try_clone().unwrap(), page_size(), 0, 0).unwrap();
            assert_eq!(probe.seals(), None);
            assert_eq!(
                MappedHeap::from_fd_strict(fd, page_size(), 0, 0).unwrap_err(),
                StatusCode::InvalidOperation
            );
            drop(probe);
            let _ = std::fs::remove_file(path);
        }

        #[test]
        fn second_ftruncate_is_refused_by_the_kernel() {
            let h = MemoryHeapBase::new(1, 0).unwrap();
            let fd = OwnedFd::from(h.to_parcel_fd().unwrap());
            assert!(rustix::fs::ftruncate(&fd, (h.size() / 2) as u64).is_err());
            assert!(rustix::fs::ftruncate(&fd, (h.size() * 2) as u64).is_err());
        }

        #[test]
        fn lying_peer_cannot_map_read_only_export_writable() {
            let h = MemoryHeapBase::new(1, FLAG_READ_ONLY).unwrap();
            let fd = OwnedFd::from(h.to_parcel_fd().unwrap());
            // flags=0 claims RW; the kernel refuses PROT_WRITE on an O_RDONLY fd.
            assert!(MappedHeap::from_fd(fd, h.size(), 0, 0).is_err());
            // Honest RO mapping works and reads what the owner writes.
            h.write_at(0, b"ro-ok").unwrap();
            let rx =
                MappedHeap::from_parcel_fd(h.to_parcel_fd().unwrap(), h.size(), 0, FLAG_READ_ONLY)
                    .unwrap();
            let mut b = [0u8; 5];
            rx.read_at(0, &mut b).unwrap();
            assert_eq!(&b, b"ro-ok");
            assert_eq!(
                rx.seals(),
                Some(SEAL_SHRINK | SEAL_GROW | SEAL_FUTURE_WRITE)
            );
        }

        #[test]
        fn strict_accepts_ro_export_and_rejects_rw_for_read_only_claim() {
            let ro = MemoryHeapBase::new(1, FLAG_READ_ONLY).unwrap();
            MappedHeap::from_fd_strict(
                OwnedFd::from(ro.to_parcel_fd().unwrap()),
                ro.size(),
                0,
                FLAG_READ_ONLY,
            )
            .unwrap();
            let rw = MemoryHeapBase::new(1, 0).unwrap();
            MappedHeap::from_fd_strict(OwnedFd::from(rw.to_parcel_fd().unwrap()), rw.size(), 0, 0)
                .unwrap();
            assert_eq!(
                MappedHeap::from_fd_strict(
                    OwnedFd::from(rw.to_parcel_fd().unwrap()),
                    rw.size(),
                    0,
                    FLAG_READ_ONLY
                )
                .unwrap_err(),
                StatusCode::BadValue
            );
        }

        #[test]
        fn seal_future_write_switches_export_to_read_only() {
            let h = MemoryHeapBase::new(1, 0).unwrap();
            let before = OwnedFd::from(h.to_parcel_fd().unwrap());
            h.seal_future_write().unwrap();
            h.write_at(0, b"owner").unwrap(); // owner mapping unaffected
            let after = OwnedFd::from(h.to_parcel_fd().unwrap());
            assert!(MappedHeap::from_fd(after, h.size(), 0, 0).is_err());
            // Documented gap: an fd exported earlier stays writable.
            assert!(MappedHeap::from_fd(before, h.size(), 0, 0).is_ok());
            // A received RW fd cannot be sealed; a received RO fd already is.
            let rw = MemoryHeapBase::new(1, 0).unwrap();
            let rx_rw =
                MappedHeap::from_parcel_fd(rw.to_parcel_fd().unwrap(), rw.size(), 0, 0).unwrap();
            assert_eq!(
                rx_rw.seal_future_write().unwrap_err(),
                StatusCode::InvalidOperation
            );
            let rx_ro =
                MappedHeap::from_parcel_fd(h.to_parcel_fd().unwrap(), h.size(), 0, FLAG_READ_ONLY)
                    .unwrap();
            rx_ro.seal_future_write().unwrap();
            // `AsFd` exports the same (read-only) handle as `to_parcel_fd`.
            assert!(backend::is_read_only_fd(h.as_fd()));
            assert!(!backend::is_read_only_fd(rw.as_fd()));
        }
    }
}
