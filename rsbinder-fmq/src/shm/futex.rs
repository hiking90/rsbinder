// Copyright 2026 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

use std::num::NonZeroU32;
use std::sync::atomic::AtomicU32;
use std::time::Duration;

use rustix::time::Timespec;

use crate::error::Result;

/// An absolute `CLOCK_MONOTONIC` instant for [`futex_wait`].
///
/// A wait that is retried — after a wake that was for someone else, after
/// `EINTR` — keeps one deadline rather than restarting a relative timeout on
/// every pass. `CLOCK_MONOTONIC` is the clock `FUTEX_WAIT_BITSET` measures
/// against by default; it does not advance while the system is suspended.
#[derive(Debug, Clone, Copy)]
pub struct Deadline(Timespec);

impl Deadline {
    /// The instant `timeout` from now.
    ///
    /// `None` when that instant cannot be expressed: past the end of the
    /// clock, or — on a 32-bit target, where the `futex` system call takes
    /// `i32` seconds and is the only one a kernel before Linux 5.1 or
    /// Android 10's seccomp filter offers — more than `i32::MAX` seconds of
    /// `CLOCK_MONOTONIC` time, about 68 years after boot. Such a deadline
    /// does not arrive within a process's life, so
    /// callers treat `None` as "no deadline":
    ///
    /// ```
    /// # use rsbinder_fmq::shm::Deadline;
    /// # let timeout = Some(std::time::Duration::from_millis(5));
    /// let deadline: Option<Deadline> = timeout.and_then(Deadline::after);
    /// ```
    ///
    /// Always `None` on WASI, where this crate has no `CLOCK_MONOTONIC` to
    /// read and [`futex_wait`] is unsupported.
    pub fn after(timeout: Duration) -> Option<Self> {
        let now = monotonic_now()?;
        let secs = i64::try_from(timeout.as_secs()).ok()?;
        let add = Timespec {
            tv_sec: secs,
            tv_nsec: timeout.subsec_nanos() as _,
        };
        let deadline = now.checked_add(add);
        // 32-bit `futex` takes `i32` seconds (pre-5.1 kernels, the Android path); past that, none.
        #[cfg(target_pointer_width = "32")]
        let deadline = deadline.filter(|d| i32::try_from(d.tv_sec).is_ok());
        deadline.map(Deadline)
    }

    /// The deadline at `at`, an `Instant` of the caller's own wait: [`after`](Self::after) the
    /// time left until it, zero once it has passed, and `None` as there.
    pub fn until(at: std::time::Instant) -> Option<Self> {
        Self::after(at.saturating_duration_since(std::time::Instant::now()))
    }

    /// Time left until the deadline; zero once it has passed.
    pub(crate) fn remaining(&self) -> Duration {
        let Some(now) = monotonic_now() else {
            return Duration::ZERO;
        };
        let left = self.0.checked_sub(now).unwrap_or_default();
        let (Ok(secs), Ok(nanos)) = (u64::try_from(left.tv_sec), u32::try_from(left.tv_nsec))
        else {
            return Duration::ZERO;
        };
        Duration::new(secs, nanos)
    }
}

#[cfg(not(target_os = "wasi"))]
fn monotonic_now() -> Option<Timespec> {
    Some(rustix::time::clock_gettime(
        rustix::time::ClockId::Monotonic,
    ))
}

// rustix has no `clock_gettime` for WASI.
#[cfg(target_os = "wasi")]
fn monotonic_now() -> Option<Timespec> {
    None
}

#[cfg(any(target_os = "linux", target_os = "android"))]
mod imp {
    use super::*;
    use crate::error::{os, Error};

    pub fn futex_wait(
        word: &AtomicU32,
        expected: u32,
        bits: NonZeroU32,
        deadline: Option<&Deadline>,
    ) -> Result<()> {
        use rustix::io::Errno;
        match wait_bitset(word, expected, deadline, bits) {
            Ok(()) => Ok(()),
            Err(Errno::AGAIN) | Err(Errno::INTR) => Ok(()),
            Err(Errno::TIMEDOUT) => Err(Error::TimedOut),
            Err(e) => Err(os(e)),
        }
    }

    #[inline]
    pub fn futex_wake(word: &AtomicU32, bits: NonZeroU32) -> Result<()> {
        wake_bitset(word, bits).map_err(os)
    }

    #[cfg(not(all(target_os = "android", target_pointer_width = "32")))]
    fn wait_bitset(
        word: &AtomicU32,
        expected: u32,
        deadline: Option<&Deadline>,
        bits: NonZeroU32,
    ) -> rustix::io::Result<()> {
        use rustix::thread::futex::{wait_bitset, Flags};
        wait_bitset(word, Flags::empty(), expected, deadline.map(|d| &d.0), bits)
    }

    #[cfg(not(all(target_os = "android", target_pointer_width = "32")))]
    #[inline]
    fn wake_bitset(word: &AtomicU32, bits: NonZeroU32) -> rustix::io::Result<()> {
        use rustix::thread::futex::{wake_bitset, Flags};
        wake_bitset(word, Flags::empty(), i32::MAX as u32, bits).map(drop)
    }

    /// The failed call's errno, as rustix would report it (`EIO` outside the kernel's range).
    #[cfg(all(target_os = "android", target_pointer_width = "32"))]
    fn last_errno() -> rustix::io::Errno {
        let raw = crate::error::errno_of(&std::io::Error::last_os_error()).raw();
        rustix::io::Errno::from_raw_os_error(raw)
    }

    // API 29's seccomp filter answers `futex_time64`, rustix's first call here, with `SIGSYS`.
    #[cfg(all(target_os = "android", target_pointer_width = "32"))]
    fn wait_bitset(
        word: &AtomicU32,
        expected: u32,
        deadline: Option<&Deadline>,
        bits: NonZeroU32,
    ) -> rustix::io::Result<()> {
        // `Deadline::after` bounds `tv_sec` to `i32` on 32-bit targets, so the casts are exact.
        let timeout = deadline.map(|d| libc::timespec {
            tv_sec: d.0.tv_sec as libc::time_t,
            tv_nsec: d.0.tv_nsec as libc::c_long,
        });
        let timeout = timeout
            .as_ref()
            .map_or(std::ptr::null(), std::ptr::from_ref);
        // SAFETY: `word` is a live `AtomicU32`; `timeout` is null or the local above; no `uaddr2`.
        let r = unsafe {
            libc::syscall(
                libc::SYS_futex,
                word.as_ptr(),
                libc::FUTEX_WAIT_BITSET,
                expected,
                timeout,
                std::ptr::null::<u32>(),
                bits.get(),
            )
        };
        if r < 0 {
            return Err(last_errno());
        }
        Ok(())
    }

    #[cfg(all(target_os = "android", target_pointer_width = "32"))]
    #[inline]
    fn wake_bitset(word: &AtomicU32, bits: NonZeroU32) -> rustix::io::Result<()> {
        // SAFETY: `word` is a live `AtomicU32`; the timeout and `uaddr2` are unused by WAKE_BITSET.
        let r = unsafe {
            libc::syscall(
                libc::SYS_futex,
                word.as_ptr(),
                libc::FUTEX_WAKE_BITSET,
                i32::MAX,
                std::ptr::null::<libc::timespec>(),
                std::ptr::null::<u32>(),
                bits.get(),
            )
        };
        if r < 0 {
            return Err(last_errno());
        }
        Ok(())
    }
}

// `UMTX_OP_WAIT_UINT`, not `_PRIVATE`: a private wait is not woken from another process.
#[cfg(target_os = "freebsd")]
mod imp {
    use super::*;
    use crate::error::{errno_of, Error};

    /// The failed call's errno as the crate reports it.
    fn last_error() -> Error {
        Error::Os(errno_of(&std::io::Error::last_os_error()))
    }

    pub fn futex_wait(
        word: &AtomicU32,
        expected: u32,
        _bits: NonZeroU32,
        deadline: Option<&Deadline>,
    ) -> Result<()> {
        let mut time = deadline.map(|d| libc::_umtx_time {
            _timeout: libc::timespec {
                tv_sec: d.0.tv_sec as libc::time_t,
                tv_nsec: d.0.tv_nsec as libc::c_long,
            },
            _flags: libc::UMTX_ABSTIME,
            _clockid: libc::CLOCK_MONOTONIC as u32,
        });
        // With a timeout, `uaddr` carries the size of the struct `uaddr2` points to.
        let (size, at) = match time.as_mut() {
            Some(t) => (
                std::mem::size_of::<libc::_umtx_time>() as *mut libc::c_void,
                std::ptr::from_mut(t).cast::<libc::c_void>(),
            ),
            None => (std::ptr::null_mut(), std::ptr::null_mut()),
        };
        // SAFETY: `word` is a live `AtomicU32` the kernel only reads; `at` is null or `time`.
        let r = unsafe {
            libc::_umtx_op(
                word.as_ptr().cast(),
                libc::UMTX_OP_WAIT_UINT,
                libc::c_ulong::from(expected),
                size,
                at,
            )
        };
        if r == 0 {
            return Ok(());
        }
        match last_error() {
            Error::Os(e) if e.raw() == libc::EINTR => Ok(()),
            Error::Os(e) if e.raw() == libc::ETIMEDOUT => Err(Error::TimedOut),
            other => Err(other),
        }
    }

    pub fn futex_wake(word: &AtomicU32, _bits: NonZeroU32) -> Result<()> {
        // SAFETY: `word` is a live `AtomicU32`; WAKE reads neither `uaddr` nor `uaddr2`.
        let r = unsafe {
            libc::_umtx_op(
                word.as_ptr().cast(),
                libc::UMTX_OP_WAKE,
                i32::MAX as libc::c_ulong,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if r < 0 {
            return Err(last_error());
        }
        Ok(())
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "freebsd")))]
mod imp {
    use super::*;
    use crate::error::Error;

    pub fn futex_wait(
        _word: &AtomicU32,
        _expected: u32,
        _bits: NonZeroU32,
        deadline: Option<&Deadline>,
    ) -> Result<()> {
        // Reads the field, which nothing else on this target does.
        let _ = deadline.map(|d| d.0);
        Err(Error::Unsupported)
    }

    pub fn futex_wake(_word: &AtomicU32, _bits: NonZeroU32) -> Result<()> {
        Err(Error::Unsupported)
    }
}

/// Sleep while `word` holds `expected`, until a [`futex_wake`] whose mask
/// intersects `bits`, or until `deadline` (`FUTEX_WAIT_BITSET`).
///
/// The futex is not private (`FUTEX_PRIVATE_FLAG` is not set): `word` is
/// normally in a shared mapping, and a waiter in one process is woken from
/// another. On Linux and Android a read-only mapping is enough to wait on
/// ([`RO_WAIT`](super::RO_WAIT)); the caller's own loads of `word` are then
/// `Relaxed` ones, the only atomic access a [`RoMapping`](super::RoMapping)
/// allows.
///
/// On FreeBSD this is `_umtx_op(UMTX_OP_WAIT_UINT)`, not its `_PRIVATE`
/// form, and two things differ. `bits` is not used: every [`futex_wake`] on
/// the word ends the wait, whatever its mask, which the `Ok` below already
/// allows for. And the word must be in a writable mapping: the kernel
/// answers a word of a read-only one with `EFAULT`.
///
/// `Ok` means "look again", not "the word changed": it is returned for a
/// wake, for a word that no longer held `expected` when the kernel checked
/// (`EAGAIN` on Linux, at once on FreeBSD), and for a signal (`EINTR`). The
/// caller re-reads the word and decides whether to wait again, with the
/// same `deadline`.
///
/// # Errors
///
/// [`Error::TimedOut`](crate::Error::TimedOut) once `deadline` has passed;
/// any other failure of the system call as [`Error::Os`](crate::Error::Os);
/// [`Error::Unsupported`](crate::Error::Unsupported) off Linux, Android and
/// FreeBSD.
pub fn futex_wait(
    word: &AtomicU32,
    expected: u32,
    bits: NonZeroU32,
    deadline: Option<&Deadline>,
) -> Result<()> {
    imp::futex_wait(word, expected, bits, deadline)
}

/// Wake every [`futex_wait`] on `word` whose mask intersects `bits`
/// (`FUTEX_WAKE_BITSET`, not private).
///
/// This is one system call whether or not anyone is waiting; a protocol
/// that wants to skip it keeps its own "someone is waiting" state in the
/// word, as [`EventFlag`](crate::EventFlag) does. On Linux and Android the
/// kernel only reads the address, so a waker whose mapping of the word is
/// read-only works too. On FreeBSD (`_umtx_op(UMTX_OP_WAKE)`) every waiter
/// on the word wakes, whatever `bits`, and a word of a read-only mapping is
/// `EFAULT`.
///
/// # Errors
///
/// Any failure of the system call as [`Error::Os`](crate::Error::Os), which
/// is `ENOSYS` from a kernel before Linux 5.1 on the 32-bit targets the
/// [module documentation](super#platforms) describes;
/// [`Error::Unsupported`](crate::Error::Unsupported) off Linux, Android and
/// FreeBSD.
#[inline]
pub fn futex_wake(word: &AtomicU32, bits: NonZeroU32) -> Result<()> {
    imp::futex_wake(word, bits)
}

#[cfg(all(test, target_os = "freebsd"))]
mod freebsd_tests {
    use super::*;
    use crate::Error;
    use std::time::Instant;

    #[test]
    fn a_wake_ends_every_wait_on_the_word_whatever_its_mask() {
        let word = AtomicU32::new(0);
        let bit_1 = NonZeroU32::MIN.saturating_add(1);
        std::thread::scope(|s| {
            let waiter = s.spawn(|| {
                let deadline = Deadline::after(Duration::from_secs(10));
                futex_wait(&word, 0, bit_1, deadline.as_ref())
            });
            while !waiter.is_finished() {
                futex_wake(&word, NonZeroU32::MIN).unwrap();
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(waiter.join().unwrap(), Ok(()));
        });
    }

    #[test]
    fn a_word_of_a_read_only_mapping_is_efault() {
        use rustix::mm::{MapFlags, ProtFlags};
        let page = rustix::param::page_size();
        let fd = super::super::create(page as u64, &super::super::CreateOptions::new("ro-wait"))
            .unwrap();
        // SAFETY: a fresh one-page mapping of `fd`, read through `word` below, unmapped last.
        let at = unsafe {
            rustix::mm::mmap(
                std::ptr::null_mut(),
                page,
                ProtFlags::READ,
                MapFlags::SHARED,
                &fd,
                0,
            )
        }
        .unwrap();
        // SAFETY: page-aligned, live until the `munmap` below; nothing stores through it.
        let word = unsafe { &*at.cast::<AtomicU32>() };
        let started = Instant::now();
        let deadline = Deadline::after(Duration::from_secs(5));
        let efault = Err(Error::Os(crate::Errno::from_raw(libc::EFAULT)));
        assert_eq!(
            futex_wait(word, 0, NonZeroU32::MIN, deadline.as_ref()),
            efault
        );
        assert_eq!(futex_wake(word, NonZeroU32::MIN), efault);
        assert!(started.elapsed() < Duration::from_secs(1));
        // SAFETY: the mapping made above; `word` is not used past this point.
        unsafe { rustix::mm::munmap(at, page) }.unwrap();
    }
}

#[cfg(all(
    test,
    any(target_os = "linux", target_os = "android", target_os = "freebsd")
))]
mod portable_tests {
    use super::*;
    use crate::Error;
    use std::time::Instant;

    #[test]
    fn a_wait_on_a_changed_word_returns_at_once() {
        let word = AtomicU32::new(1);
        futex_wait(&word, 0, NonZeroU32::MIN, None).unwrap();
    }

    #[test]
    fn a_wait_times_out_at_its_deadline() {
        let word = AtomicU32::new(0);
        let started = Instant::now();
        let deadline = Deadline::after(Duration::from_millis(50));
        assert_eq!(
            futex_wait(&word, 0, NonZeroU32::MIN, deadline.as_ref()).unwrap_err(),
            Error::TimedOut
        );
        assert!(started.elapsed() >= Duration::from_millis(50));
    }

    #[test]
    fn a_wake_ends_a_wait_in_another_thread() {
        let word = AtomicU32::new(0);
        std::thread::scope(|s| {
            let waiter = s.spawn(|| {
                let deadline = Deadline::after(Duration::from_secs(10));
                futex_wait(&word, 0, NonZeroU32::MIN, deadline.as_ref())
            });
            // Repeated: the first wake may come before the waiter sleeps.
            while !waiter.is_finished() {
                futex_wake(&word, NonZeroU32::MIN).unwrap();
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(waiter.join().unwrap(), Ok(()));
        });
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "android")))]
mod tests {
    use super::*;
    use crate::Error;

    const BIT_0: NonZeroU32 = NonZeroU32::MIN;
    const BIT_1: NonZeroU32 = BIT_0.saturating_add(1);

    #[test]
    fn a_wake_reaches_only_a_waiter_whose_mask_intersects() {
        // The word never changes, so a waiter returns only for a wake or its deadline.
        let word = AtomicU32::new(0);
        std::thread::scope(|s| {
            let other = s.spawn(|| {
                let deadline = Deadline::after(Duration::from_millis(300));
                futex_wait(&word, 0, BIT_1, deadline.as_ref())
            });
            let waiter = s.spawn(|| {
                let deadline = Deadline::after(Duration::from_secs(10));
                futex_wait(&word, 0, BIT_0, deadline.as_ref())
            });
            // Repeated: the first wake may come before the waiter sleeps.
            while !waiter.is_finished() {
                futex_wake(&word, BIT_0).unwrap();
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(waiter.join().unwrap(), Ok(()));
            // `other` may not have slept yet; a wake that ignored the mask would reach it here.
            for _ in 0..10 {
                futex_wake(&word, BIT_0).unwrap();
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(other.join().unwrap(), Err(Error::TimedOut));
        });
    }
}

#[cfg(all(test, not(target_os = "wasi")))]
mod deadline_tests {
    use super::*;

    #[test]
    fn a_timeout_past_the_clock_has_no_deadline() {
        assert!(Deadline::after(Duration::MAX).is_none());
        assert!(Deadline::after(Duration::from_secs(1)).is_some());
    }

    #[test]
    fn a_deadline_counts_down_to_zero() {
        let deadline = Deadline::after(Duration::from_millis(200)).unwrap();
        let left = deadline.remaining();
        assert!(left <= Duration::from_millis(200), "{left:?}");
        assert!(left > Duration::from_millis(100), "{left:?}");
        let passed = Deadline::after(Duration::ZERO).unwrap();
        std::thread::sleep(Duration::from_millis(1));
        assert_eq!(passed.remaining(), Duration::ZERO);
    }
}
