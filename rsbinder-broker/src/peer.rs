// Copyright 2026 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Who is at the other end of a connection the broker accepted: what the
//! system vouches for, read once when the connection is taken.
//!
//! Linux and Android read `SO_PEERCRED`. The others read `getpeereid` for
//! the effective uid, and the pid where the system has one: `LOCAL_PEERCRED`
//! on FreeBSD (13 and later), `LOCAL_PEERPID` on macOS. A pid the system does
//! not give is 0, also on Linux when the peer is not visible in this
//! process's pid namespace.
//!
//! These are for a connection that came from `accept`. The process the
//! broker runs in knows itself: [`this_process`].

use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;

use crate::broker::Peer;

/// This process, for the connection the broker's own process hands it.
pub fn this_process() -> Peer {
    Peer {
        pid: i32::try_from(std::process::id()).unwrap_or(0),
        euid: rustix::process::geteuid().as_raw(),
    }
}

/// A type `option` may read: integers, raw pointers, and what is made of them alone.
///
/// # Safety
///
/// Every byte pattern of the type's size is a value of it: `option`'s `assume_init` relies on it.
#[expect(unsafe_code, reason = "each impl makes the promise `option` relies on")]
unsafe trait Plain: Copy {}

// SAFETY: `pid_t`, `uid_t`, `gid_t`: integers.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[expect(unsafe_code, reason = "the promise of `Plain`")]
unsafe impl Plain for libc::ucred {}
// SAFETY: integers, an integer array, and a union of an integer and a raw pointer.
#[cfg(target_os = "freebsd")]
#[expect(unsafe_code, reason = "the promise of `Plain`")]
unsafe impl Plain for libc::xucred {}
// SAFETY: an integer.
#[cfg(target_os = "macos")]
#[expect(unsafe_code, reason = "the promise of `Plain`")]
unsafe impl Plain for libc::pid_t {}

/// Reads `option` of `stream` into a zeroed `T`.
#[expect(unsafe_code, reason = "getsockopt has no safe form for these options")]
fn option<T: Plain>(stream: &UnixStream, level: libc::c_int, option: libc::c_int) -> io::Result<T> {
    let mut value = std::mem::MaybeUninit::<T>::zeroed();
    let mut len = libc::socklen_t::try_from(std::mem::size_of::<T>())
        .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    // SAFETY: `value` is `len` writable bytes; `stream` keeps the descriptor open for the call.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            level,
            option,
            value.as_mut_ptr().cast(),
            &mut len,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: zeroed, then bytes the system wrote; every byte pattern is a value of a `T: Plain`.
    Ok(unsafe { value.assume_init() })
}

/// The peer of a Unix socket by `SO_PEERCRED`.
///
/// # Errors
///
/// The system's, for a socket that has no peer credentials.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn peer_credentials(stream: &UnixStream) -> io::Result<Peer> {
    let peer: libc::ucred = option(stream, libc::SOL_SOCKET, libc::SO_PEERCRED)?;
    Ok(Peer {
        pid: peer.pid.max(0),
        euid: peer.uid,
    })
}

/// The peer of a Unix socket by `getpeereid`, and its pid where the system
/// has one.
///
/// # Errors
///
/// `InvalidInput` for a socket that is not of the Unix family (macOS answers
/// uid 0 for one), and the system's, for a socket that has no peer.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
#[expect(unsafe_code, reason = "getpeereid is libc's alone")]
pub fn peer_credentials(stream: &UnixStream) -> io::Result<Peer> {
    use std::os::fd::AsFd;

    let local = rustix::net::getsockname(stream.as_fd())?;
    if local.address_family() != rustix::net::AddressFamily::UNIX {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut euid: libc::uid_t = 0;
    let mut egid: libc::gid_t = 0;
    // SAFETY: `stream` keeps the descriptor open; the two are out-parameters of their types.
    if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut euid, &mut egid) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Peer {
        pid: peer_pid(stream),
        euid,
    })
}

/// `LOCAL_PEERCRED`'s `cr_pid`; 0 when the system does not say.
#[cfg(target_os = "freebsd")]
#[expect(unsafe_code, reason = "the pid is in a union of the C struct")]
fn peer_pid(stream: &UnixStream) -> i32 {
    let Ok(cred) = option::<libc::xucred>(stream, libc::SOL_LOCAL, libc::LOCAL_PEERCRED) else {
        return 0;
    };
    // SAFETY: `cr_pid` is a `pid_t` in every state of the union.
    let pid = unsafe { cred.cr_pid__c_anonymous_union.cr_pid };
    if cred.cr_version == libc::XUCRED_VERSION {
        pid.max(0)
    } else {
        0
    }
}

/// `LOCAL_PEERPID`; 0 when the system does not say.
#[cfg(target_os = "macos")]
fn peer_pid(stream: &UnixStream) -> i32 {
    option::<libc::pid_t>(stream, libc::SOL_LOCAL, libc::LOCAL_PEERPID).map_or(0, |pid| pid.max(0))
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "freebsd",
    target_os = "macos"
)))]
fn peer_pid(_stream: &UnixStream) -> i32 {
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    #[test]
    fn an_accepted_connection_is_this_process_to_itself() {
        let dir = std::env::temp_dir().join(format!("rsb-peer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s");
        let listener = UnixListener::bind(&path).unwrap();
        let _client = UnixStream::connect(&path).unwrap();
        let (accepted, _) = listener.accept().unwrap();
        let peer = peer_credentials(&accepted).unwrap();
        let me = this_process();
        assert_eq!(peer.euid, me.euid);
        // A system that gives no pid says 0; one that gives it gives this process's.
        if cfg!(any(
            target_os = "linux",
            target_os = "android",
            target_os = "freebsd",
            target_os = "macos"
        )) {
            assert_eq!(peer.pid, me.pid);
        } else {
            assert_eq!(peer.pid, 0);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
