// Copyright 2026 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! What the system tells of a process, for tests that count what a topic leaves behind: its
//! memfds and its threads. `/proc` on Linux and Android, `sysctl` on FreeBSD.
//!
//! FreeBSD tells a memfd from another POSIX shared memory object neither by its fd
//! (`KF_TYPE_SHM`) nor by its mapping (`KVME_FLAG_POSIXSHM`, path `anon` for both), so there
//! every such object counts. Shared by the unit tests, `tests/two_process.rs` and the tests
//! crate's `topic_fleet` (each includes this file by `#[path]`).

#![allow(
    dead_code,
    unused_imports,
    reason = "each test that includes this file uses a part of it"
)]

/// The memfds of process `pid`: the fds open on one, and the mappings of one. `None` when the
/// process cannot be read (gone, or another user's).
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) fn memfds(pid: u32) -> Option<(usize, usize)> {
    let fds = std::fs::read_dir(format!("/proc/{pid}/fd"))
        .ok()?
        .filter_map(|entry| std::fs::read_link(entry.ok()?.path()).ok())
        .filter(|target| target.to_string_lossy().starts_with("/memfd:"))
        .count();
    let maps = std::fs::read_to_string(format!("/proc/{pid}/maps")).ok()?;
    let maps = maps.lines().filter(|line| line.contains("/memfd:")).count();
    Some((fds, maps))
}

/// The names of the threads of process `pid` (`comm`). `None` when the process cannot be read.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) fn thread_names(pid: u32) -> Option<Vec<String>> {
    let tasks = std::fs::read_dir(format!("/proc/{pid}/task")).ok()?;
    let names = tasks.filter_map(Result::ok).map(|task| {
        let comm = std::fs::read_to_string(task.path().join("comm")).unwrap_or_default();
        comm.trim_end().to_owned()
    });
    Some(names.collect())
}

/// The fds open in process `pid`, and how many of them are sockets. `None` when the process
/// cannot be read.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) fn fd_count(pid: u32) -> Option<(usize, usize)> {
    let fds: Vec<_> = std::fs::read_dir(format!("/proc/{pid}/fd"))
        .ok()?
        .filter_map(Result::ok)
        .collect();
    let sockets = fds.iter().filter(|fd| {
        let target = std::fs::read_link(fd.path());
        target.is_ok_and(|target| target.to_string_lossy().starts_with("socket:"))
    });
    Some((fds.len(), sockets.count()))
}

/// The pid of a process whose command is `name`, if one runs.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) fn find(name: &str) -> Option<u32> {
    std::fs::read_dir("/proc")
        .ok()?
        .filter_map(Result::ok)
        .filter(|entry| {
            let comm = std::fs::read_to_string(entry.path().join("comm"));
            comm.is_ok_and(|comm| comm.trim() == name)
        })
        .find_map(|entry| entry.file_name().to_str()?.parse().ok())
}

#[cfg(target_os = "freebsd")]
pub(crate) use self::freebsd::{fd_count, find, memfds, thread_names};

#[cfg(target_os = "freebsd")]
mod freebsd {
    /// `KVME_FLAG_POSIXSHM` of `<sys/user.h>`, which the libc crate does not name.
    const KVME_FLAG_POSIXSHM: libc::c_int = 0x100;

    /// What `sysctl` answers for `mib`; `None` when it fails.
    fn sysctl(mib: &[libc::c_int]) -> Option<Vec<u8>> {
        let levels = u32::try_from(mib.len()).ok()?;
        // A quarter more than asked, for what arrives between the two calls; `ENOMEM` again.
        for _ in 0..4 {
            let mut len = 0;
            let none = std::ptr::null_mut();
            // SAFETY: a size query: no buffer, and `len` receives the size.
            let asked = unsafe { libc::sysctl(mib.as_ptr(), levels, none, &mut len, none, 0) };
            if asked != 0 {
                return None;
            }
            len += len / 4;
            let mut buffer = vec![0u8; len];
            let into = buffer.as_mut_ptr().cast();
            // SAFETY: `buffer` holds `len` bytes, and `len` receives how many were written.
            let read = unsafe { libc::sysctl(mib.as_ptr(), levels, into, &mut len, none, 0) };
            if read == 0 {
                buffer.truncate(len);
                return Some(buffer);
            }
            if std::io::Error::last_os_error().raw_os_error() != Some(libc::ENOMEM) {
                return None;
            }
        }
        None
    }

    /// What `sysctl` answers for `kern.proc.<what>.<pid>`.
    fn read(what: libc::c_int, pid: u32) -> Option<Vec<u8>> {
        let pid = libc::c_int::try_from(pid).ok()?;
        sysctl(&[libc::CTL_KERN, libc::KERN_PROC, what, pid])
    }

    /// The `kinfo_proc` records of an answer: one a process, or a thread with
    /// `KERN_PROC_INC_THREAD`.
    fn processes(buffer: &[u8]) -> Vec<libc::kinfo_proc> {
        let size = std::mem::size_of::<libc::kinfo_proc>();
        let records = buffer.chunks_exact(size).map(|record| {
            assert_eq!(
                usize::try_from(int(record, 0)).ok(),
                Some(size),
                "ki_structsize"
            );
            // SAFETY: `record` is one whole `kinfo_proc` as the kernel wrote it (size checked).
            unsafe { std::ptr::read_unaligned(record.as_ptr().cast::<libc::kinfo_proc>()) }
        });
        records.collect()
    }

    /// The `int` at byte `at` of a record.
    fn int(record: &[u8], at: usize) -> libc::c_int {
        let bytes = record[at..at + 4].try_into().unwrap();
        libc::c_int::from_ne_bytes(bytes)
    }

    /// The records of a packed `kern.proc.filedesc` or `kern.proc.vmmap` answer, each led by its
    /// size (`kf_structsize`, `kve_structsize`).
    fn packed(buffer: &[u8]) -> Vec<&[u8]> {
        let mut records = Vec::new();
        let mut rest = buffer;
        while rest.len() >= 8 {
            let size = usize::try_from(int(rest, 0)).unwrap_or(0);
            if size < 8 || size > rest.len() {
                break;
            }
            records.push(&rest[..size]);
            rest = &rest[size..];
        }
        records
    }

    pub(crate) fn memfds(pid: u32) -> Option<(usize, usize)> {
        // `kf_type` follows `kf_structsize`; `kve_type` too, then three `uint64_t`, the
        // `uint64_t` `kve_vn_fileid`, the `uint32_t` `kve_vn_fsid_freebsd11` and `kve_flags`.
        let files = read(libc::KERN_PROC_FILEDESC, pid)?;
        let fds = packed(&files)
            .iter()
            .filter(|file| int(file, 4) == libc::KF_TYPE_SHM)
            .count();
        let maps = read(libc::KERN_PROC_VMMAP, pid)?;
        let maps = packed(&maps)
            .iter()
            .filter(|map| int(map, 44) & KVME_FLAG_POSIXSHM != 0)
            .count();
        Some((fds, maps))
    }

    /// A NUL-terminated name the kernel wrote into a fixed array (`ki_tdname`, `ki_comm`).
    fn name(chars: &[libc::c_char]) -> String {
        let bytes: Vec<u8> = chars
            .iter()
            .map(|&c| c as u8)
            .take_while(|&b| b != 0)
            .collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    pub(crate) fn thread_names(pid: u32) -> Option<Vec<String>> {
        let threads = read(libc::KERN_PROC_PID | libc::KERN_PROC_INC_THREAD, pid)?;
        let threads = processes(&threads);
        Some(
            threads
                .iter()
                .map(|thread| name(&thread.ki_tdname))
                .collect(),
        )
    }

    pub(crate) fn fd_count(pid: u32) -> Option<(usize, usize)> {
        // `kf_fd` follows `kf_type`; the cwd, root and text entries have a negative one.
        let files = read(libc::KERN_PROC_FILEDESC, pid)?;
        let fds: Vec<_> = packed(&files)
            .into_iter()
            .filter(|file| int(file, 8) >= 0)
            .collect();
        let sockets = fds
            .iter()
            .filter(|file| int(file, 4) == libc::KF_TYPE_SOCKET);
        Some((fds.len(), sockets.count()))
    }

    pub(crate) fn find(wanted: &str) -> Option<u32> {
        let all = sysctl(&[libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PROC])?;
        let found = processes(&all)
            .into_iter()
            .find(|p| name(&p.ki_comm) == wanted)?;
        u32::try_from(found.ki_pid).ok()
    }
}
