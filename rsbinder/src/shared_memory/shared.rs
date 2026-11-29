// Copyright 2026 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! `SharedMemory`; documented in the parent module, section "SharedMemory".

use std::os::fd::{AsFd, OwnedFd};

use super::heap::{MappedHeap, MemoryHeapBase};
use super::{IMemoryHeap, FLAG_MEMFD_ALLOW_SEALING, FLAG_READ_ONLY};
use crate::error::{Result, StatusCode};
use crate::file_descriptor::ParcelFileDescriptor;
use crate::parcel::Parcel;
use crate::parcelable::{Deserialize, DeserializeOption, Serialize, SerializeOption};

/// One anonymous shared region identified by its fd alone.
///
/// Created locally with [`create`](Self::create) (owner, always
/// writable) or adopted from a received fd with
/// [`from_fd`](Self::from_fd) / parcel deserialization. Serializes as a
/// bare `ParcelFileDescriptor`.
#[derive(Debug)]
pub struct SharedMemory(Inner);

#[derive(Debug)]
enum Inner {
    Owner(MemoryHeapBase),
    Mapped(MappedHeap),
}

impl SharedMemory {
    /// Allocate `size` bytes (page-rounded), mapped read/write.
    /// Equivalent to `ASharedMemory_create(name, size)`: the region is
    /// grow/shrink-sealed but stays sealable so
    /// [`seal_read_only`](Self::seal_read_only) works later.
    pub fn create(size: usize) -> Result<Self> {
        Self::create_named(size, "SharedMemory")
    }

    /// [`create`](Self::create) with a debug name.
    pub fn create_named(size: usize, name: &str) -> Result<Self> {
        Ok(Self(Inner::Owner(MemoryHeapBase::new_named(
            size,
            FLAG_MEMFD_ALLOW_SEALING,
            name,
        )?)))
    }

    /// Adopt a received shared-memory fd, recovering its size from the
    /// fd (see the module doc, "SharedMemory") and mapping it read/write — or read-only
    /// when the fd is write-protected (`F_SEAL_WRITE` /
    /// `F_SEAL_FUTURE_WRITE` on Linux/Android — how `ASharedMemory_setProt`
    /// enforces read-only on memfd —, a legacy `/dev/ashmem` fd whose
    /// `ASHMEM_GET_PROT_MASK` lacks `PROT_WRITE` — how it enforces
    /// read-only on ashmem, where the kernel refuses a writable mapping —,
    /// or an fd open `O_RDONLY` on Linux/Android or macOS).
    ///
    /// The fd is not required to be shrink-sealed, so a sender that
    /// `ftruncate`s it after this call makes the next
    /// [`read_at`](Self::read_at) / [`write_at`](Self::write_at) in this
    /// process die with `SIGBUS`. The [`Deserialize`] impls call this
    /// function, so a parcel-received `SharedMemory` carries the same risk.
    /// It is not refused because the memfd path of libcutils
    /// `ashmem_create_region` adds `F_SEAL_SHRINK` only in builds that
    /// carry the security fix "Add seal if ashmem-dev is backed by memfd"
    /// (`android-14.0.0_r22`–`r27` and `r29` on; backports are in later
    /// tags of the 11–14 `android-platform-*` and `android-security-*`
    /// series, in no `android-11`/`12`/`13` release tag); a build without
    /// it running with memfd sends unsealed fds. A receiver that does not
    /// trust its sender takes the fd as a `ParcelFileDescriptor` and maps it with
    /// [`MappedHeap::from_fd_strict`] and [`region_size`].
    /// `from_fd_strict` refuses a legacy `/dev/ashmem` fd, so it refuses
    /// every ashmem sender (libcutils' choice unless `sys.use_memfd` is set
    /// or, from Android 17, the device and app meet its memfd
    /// requirements); an ashmem region cannot be resized once mapped, so this
    /// function alone already rules out the `SIGBUS` for such a sender.
    pub fn from_fd(fd: OwnedFd) -> Result<Self> {
        let size = region_size(&fd)?;
        let flags = if write_sealed(&fd) { FLAG_READ_ONLY } else { 0 };
        Ok(Self(Inner::Mapped(MappedHeap::from_fd(
            fd, size, 0, flags,
        )?)))
    }

    /// Byte length of the region.
    pub fn size(&self) -> usize {
        match &self.0 {
            Inner::Owner(h) => h.size(),
            Inner::Mapped(h) => h.size(),
        }
    }

    /// Whether this mapping is read-only.
    pub fn is_read_only(&self) -> bool {
        match &self.0 {
            Inner::Owner(_) => false,
            Inner::Mapped(h) => h.flags() & FLAG_READ_ONLY != 0,
        }
    }

    /// Copy out of the region. See [`MemoryHeapBase::read_at`].
    pub fn read_at(&self, off: usize, dst: &mut [u8]) -> Result<()> {
        match &self.0 {
            Inner::Owner(h) => h.read_at(off, dst),
            Inner::Mapped(h) => h.read_at(off, dst),
        }
    }

    /// Copy into the region. See [`MemoryHeapBase::write_at`].
    pub fn write_at(&self, off: usize, src: &[u8]) -> Result<()> {
        match &self.0 {
            Inner::Owner(h) => h.write_at(off, src),
            Inner::Mapped(h) => h.write_at(off, src),
        }
    }

    /// Raw base pointer of the local mapping. See
    /// [`MemoryHeapBase::as_ptr`].
    pub fn as_ptr(&self) -> Option<*mut u8> {
        match &self.0 {
            Inner::Owner(h) => h.as_ptr(),
            Inner::Mapped(h) => h.as_ptr(),
        }
    }

    /// Seal the region against **future** writable mappings
    /// (`ASharedMemory_setProt(fd, PROT_READ)` on memfd). Existing
    /// mappings — including this process's — stay writable. See
    /// [`MemoryHeapBase::seal_future_write`] for the macOS caveat.
    pub fn seal_read_only(&self) -> Result<()> {
        match &self.0 {
            Inner::Owner(h) => h.seal_future_write(),
            Inner::Mapped(h) => h.seal_future_write(),
        }
    }

    /// `dup` the fd into a parcelable handle (the wire form).
    pub fn to_parcel_fd(&self) -> Result<ParcelFileDescriptor> {
        match &self.0 {
            Inner::Owner(h) => h.to_parcel_fd(),
            Inner::Mapped(h) => h.to_parcel_fd(),
        }
    }

    /// Borrow the backing heap through the trait surface.
    pub fn as_heap(&self) -> &dyn IMemoryHeap {
        match &self.0 {
            Inner::Owner(h) => h,
            Inner::Mapped(h) => h,
        }
    }
}

impl AsFd for SharedMemory {
    fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        match &self.0 {
            Inner::Owner(h) => h.as_fd(),
            Inner::Mapped(h) => h.as_fd(),
        }
    }
}

impl Serialize for SharedMemory {
    fn serialize(&self, parcel: &mut Parcel) -> Result<()> {
        self.to_parcel_fd()?.serialize(parcel)
    }
}

impl SerializeOption for SharedMemory {
    fn serialize_option(this: Option<&Self>, parcel: &mut Parcel) -> Result<()> {
        match this {
            Some(s) => s.serialize(parcel),
            None => ParcelFileDescriptor::serialize_option(None, parcel),
        }
    }
}

impl Deserialize for SharedMemory {
    fn deserialize(parcel: &mut Parcel) -> Result<Self> {
        let pfd: ParcelFileDescriptor = parcel.read()?;
        Self::from_fd(OwnedFd::from(pfd))
    }
}

impl DeserializeOption for SharedMemory {
    fn deserialize_option(parcel: &mut Parcel) -> Result<Option<Self>> {
        match ParcelFileDescriptor::deserialize_option(parcel)? {
            Some(pfd) => Ok(Some(Self::from_fd(OwnedFd::from(pfd))?)),
            None => Ok(None),
        }
    }
}

/// Size of a shared-memory region from its fd alone (libcutils
/// `ashmem_get_size_region`).
pub fn region_size<F: AsFd>(fd: F) -> Result<usize> {
    let size = rsbinder_fmq::shm::region_size(fd.as_fd())?;
    usize::try_from(size).map_err(|_| StatusCode::BadValue)
}

/// libcutils `__ashmem_is_ashmem`; a peer's fd must pass it before any ashmem ioctl.
pub(crate) fn is_ashmem_fd(fd: std::os::fd::BorrowedFd<'_>) -> bool {
    rsbinder_fmq::shm::is_ashmem_fd(fd)
}

/// Whether the kernel refuses `fd` a writable mapping, by what the fd itself reports:
/// `rsbinder_fmq::shm::write_refused` (access mode, ashmem prot mask, write seals, and on
/// FreeBSD the fd's capsicum rights).
pub(crate) fn write_sealed<F: AsFd>(fd: F) -> bool {
    rsbinder_fmq::shm::write_refused(fd.as_fd())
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

    fn page() -> usize {
        rustix::param::page_size()
    }

    #[test]
    fn create_then_adopt_by_fd_recovers_size_and_shares_pages() {
        let owner = SharedMemory::create(page() + 1).unwrap();
        assert_eq!(owner.size(), page() * 2);
        assert!(!owner.is_read_only());
        let rx = SharedMemory::from_fd(OwnedFd::from(owner.to_parcel_fd().unwrap())).unwrap();
        assert_eq!(rx.size(), page() * 2);
        assert!(!rx.is_read_only());
        owner.write_at(page(), b"shm").unwrap();
        let mut b = [0u8; 3];
        rx.read_at(page(), &mut b).unwrap();
        assert_eq!(&b, b"shm");
        assert_eq!(rx.as_heap().size(), page() * 2);
    }

    #[test]
    fn region_size_rejects_non_region_fd() {
        // A socket reports st_size 0 and is not ashmem.
        let (a, _b) = std::os::unix::net::UnixStream::pair().unwrap();
        assert!(region_size(&a).is_err());
    }

    /// Kernel-mode parcel round trip (no driver needed): wire form == bare `ParcelFileDescriptor`.
    #[test]
    fn parcel_roundtrip_is_a_bare_fd() {
        let owner = SharedMemory::create(page()).unwrap();
        owner.write_at(0, b"parcel").unwrap();
        let mut p = Parcel::new();
        p.write(&owner).unwrap();
        p.write(&Option::<SharedMemory>::None).unwrap();
        p.set_data_position(0);
        let pfd: ParcelFileDescriptor = p.read().unwrap();
        let rx = SharedMemory::from_fd(OwnedFd::from(pfd)).unwrap();
        let mut b = [0u8; 6];
        rx.read_at(0, &mut b).unwrap();
        assert_eq!(&b, b"parcel");
        let none: Option<SharedMemory> = p.read().unwrap();
        assert!(none.is_none());

        let mut p = Parcel::new();
        p.write(&owner).unwrap();
        p.set_data_position(0);
        let rx2: SharedMemory = p.read().unwrap();
        assert_eq!(rx2.size(), page());
    }

    #[test]
    fn sealed_read_only_is_detected_by_receiver() {
        let owner = SharedMemory::create(page()).unwrap();
        owner.seal_read_only().unwrap();
        owner.write_at(0, b"ok").unwrap(); // existing mapping stays writable
        let rx = SharedMemory::from_fd(OwnedFd::from(owner.to_parcel_fd().unwrap())).unwrap();
        assert!(rx.is_read_only());
        assert_eq!(
            rx.write_at(0, b"xx").unwrap_err(),
            StatusCode::PermissionDenied
        );
        let mut b = [0u8; 2];
        rx.read_at(0, &mut b).unwrap();
        assert_eq!(&b, b"ok");
    }

    /// An unsealed memfd reopened `O_RDONLY` takes no writable mapping: it is adopted read-only.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn an_fd_reopened_read_only_is_adopted_read_only() {
        use std::os::fd::AsRawFd;
        let owner = SharedMemory::create(page()).unwrap();
        owner.write_at(0, b"ok").unwrap();
        let path = format!("/proc/self/fd/{}", owner.as_fd().as_raw_fd());
        let file = match std::fs::File::open(path) {
            Ok(file) => file,
            // An enforcing SELinux domain has no `open` on its own memfd.
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => return,
            Err(e) => panic!("reopen O_RDONLY: {e}"),
        };
        let rx = SharedMemory::from_fd(OwnedFd::from(file)).unwrap();
        assert!(rx.is_read_only());
        let mut b = [0u8; 2];
        rx.read_at(0, &mut b).unwrap();
        assert_eq!(&b, b"ok");
    }

    /// A named shared memory object opened `O_RDONLY` takes no writable mapping: adopted read-only.
    #[cfg(target_os = "freebsd")]
    #[test]
    fn a_shm_object_opened_read_only_is_adopted_read_only() {
        use rustix::fs::Mode;
        use rustix::shm::OFlags;
        let name = format!("/rsbinder-ro-{}", std::process::id());
        let open = |flags| rustix::shm::open(name.as_str(), flags, Mode::RUSR | Mode::WUSR);
        let writable = open(OFlags::RDWR | OFlags::CREATE | OFlags::EXCL).unwrap();
        let read_only = open(OFlags::RDONLY).unwrap();
        // The two fds keep the object.
        rustix::shm::unlink(name.as_str()).unwrap();
        rustix::fs::ftruncate(&writable, page() as u64).unwrap();
        assert_eq!(rustix::io::pwrite(&writable, b"ok", 0).unwrap(), 2);
        let rx = SharedMemory::from_fd(read_only).unwrap();
        assert!(rx.is_read_only());
        let mut b = [0u8; 2];
        rx.read_at(0, &mut b).unwrap();
        assert_eq!(&b, b"ok");
    }

    /// Linux seals the file, which any holder may; macOS and FreeBSD limit the exported fd,
    /// which only its owner makes.
    #[test]
    fn a_received_region_can_be_sealed_only_where_the_seal_is_the_files() {
        let owner = SharedMemory::create(page()).unwrap();
        let rx = SharedMemory::from_fd(OwnedFd::from(owner.to_parcel_fd().unwrap())).unwrap();
        let r = rx.seal_read_only();
        if cfg!(any(target_os = "macos", target_os = "freebsd")) {
            assert_eq!(r.unwrap_err(), StatusCode::InvalidOperation);
        } else {
            r.unwrap();
        }
    }
}
