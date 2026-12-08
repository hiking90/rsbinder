// Copyright 2026 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! A `Descriptor` over a unix socket: fds as `SCM_RIGHTS`, the rest as a
//! little-endian record. The C++ peer in `tests/cpp/libfmq_peer.cpp` speaks
//! the same record, so keep the two in step:
//!
//! ```text
//! u32 len            bytes that follow
//! u32 quantum
//! u32 flags          MQFlavor value
//! u32 n_grantors
//! u32 n_ints
//! n_grantors × { u32 fd_index, u32 offset, u64 extent }
//! n_ints × i32
//! ```

#![allow(dead_code)]

use std::io::{IoSlice, IoSliceMut};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use rsbinder_fmq::{AttachPolicy, Descriptor, Flavor, Grantor, MessageQueue};

/// Elements in the stream a peer test writes and reads: `0..COUNT`.
pub const COUNT: u32 = 5000;
pub const WAIT: Option<Duration> = Some(Duration::from_secs(10));

pub fn policy() -> AttachPolicy {
    AttachPolicy::new(1 << 16).require_event_flag(true)
}

pub fn expected_sum() -> u64 {
    (0..COUNT).map(u64::from).sum()
}

pub fn write_all(q: &mut MessageQueue<u32>) {
    let mut next = 0u32;
    let mut batch = [0u32; 5];
    while next < COUNT {
        let n = batch.len().min((COUNT - next) as usize);
        for slot in &mut batch[..n] {
            *slot = next;
            next += 1;
        }
        q.write_blocking(&batch[..n], WAIT).expect("write_blocking");
    }
}

pub fn read_all(q: &mut MessageQueue<u32>) {
    let mut next = 0u32;
    let mut buf = [0u32; 7];
    let mut sum = 0u64;
    while next < COUNT {
        let n = buf.len().min((COUNT - next) as usize);
        q.read_blocking(&mut buf[..n], WAIT).expect("read_blocking");
        for &v in &buf[..n] {
            assert_eq!(v, next);
            sum += u64::from(v);
            next += 1;
        }
    }
    assert_eq!(sum, expected_sum());
}

/// The whole of `map` as 8-byte words: the counters a peer that breaks the protocol rewrites.
#[cfg(target_has_atomic = "64")]
pub fn counters(
    map: rsbinder_fmq::shm::Mapping,
) -> rsbinder_fmq::shm::Words<std::sync::atomic::AtomicU64> {
    let words = map.len() / 8;
    map.carve().words64(0, words).expect("8-aligned words")
}

pub fn send_descriptor(sock: &UnixStream, desc: &Descriptor) {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&desc.quantum.to_le_bytes());
    bytes.extend_from_slice(&desc.flavor.flags().to_le_bytes());
    bytes.extend_from_slice(&(desc.grantors.len() as u32).to_le_bytes());
    bytes.extend_from_slice(&(desc.ints.len() as u32).to_le_bytes());
    for g in &desc.grantors {
        bytes.extend_from_slice(&g.fd_index.to_le_bytes());
        bytes.extend_from_slice(&g.offset.to_le_bytes());
        bytes.extend_from_slice(&g.extent.to_le_bytes());
    }
    for i in &desc.ints {
        bytes.extend_from_slice(&i.to_le_bytes());
    }
    let fds: Vec<_> = desc.fds.iter().map(|fd| fd.as_fd()).collect();
    let mut space = vec![MaybeUninit::<u8>::uninit(); rustix::cmsg_space!(ScmRights(8))];
    let mut control = rustix::net::SendAncillaryBuffer::new(&mut space);
    assert!(control.push(rustix::net::SendAncillaryMessage::ScmRights(&fds)));
    let len = (bytes.len() as u32).to_le_bytes();
    let sent = rustix::net::sendmsg(
        sock,
        &[IoSlice::new(&len), IoSlice::new(&bytes)],
        &mut control,
        rustix::net::SendFlags::empty(),
    )
    .expect("sendmsg");
    assert_eq!(sent, 4 + bytes.len());
}

pub fn recv_descriptor(sock: &UnixStream) -> Descriptor {
    let mut data = vec![0u8; 4096];
    let mut space = vec![MaybeUninit::<u8>::uninit(); rustix::cmsg_space!(ScmRights(8))];
    let mut control = rustix::net::RecvAncillaryBuffer::new(&mut space);
    let msg = rustix::net::recvmsg(
        sock,
        &mut [IoSliceMut::new(&mut data)],
        &mut control,
        rustix::net::RecvFlags::empty(),
    )
    .expect("recvmsg");
    let mut fds: Vec<OwnedFd> = Vec::new();
    for m in control.drain() {
        if let rustix::net::RecvAncillaryMessage::ScmRights(received) = m {
            fds.extend(received);
        }
    }
    let data = &data[..msg.bytes];
    let u32_at = |o: usize| u32::from_le_bytes(data[o..o + 4].try_into().unwrap());
    let len = u32_at(0) as usize;
    assert_eq!(len + 4, data.len(), "descriptor record length");
    let quantum = u32_at(4);
    let flavor = Flavor::from_flags(u32_at(8)).expect("flavor");
    let n_grantors = u32_at(12) as usize;
    let n_ints = u32_at(16) as usize;
    let mut o = 20;
    let mut grantors = Vec::with_capacity(n_grantors);
    for _ in 0..n_grantors {
        grantors.push(Grantor {
            fd_index: u32_at(o),
            offset: u32_at(o + 4),
            extent: u64::from_le_bytes(data[o + 8..o + 16].try_into().unwrap()),
        });
        o += 16;
    }
    let mut ints = Vec::with_capacity(n_ints);
    for _ in 0..n_ints {
        ints.push(u32_at(o) as i32);
        o += 4;
    }
    Descriptor {
        fds,
        ints,
        grantors,
        quantum,
        flavor,
    }
}

pub fn sock_path(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!("rsbinder-fmq-{}-{tag}.sock", std::process::id()))
}

/// The path of a bound socket, removed on drop so that a failed assertion leaves no file.
pub struct SockFile(pub PathBuf);

impl SockFile {
    /// Bind the socket of `tag` in place of whatever file an earlier run left there.
    pub fn bind(tag: &str) -> (Self, UnixListener) {
        let path = Self(sock_path(tag));
        let _ = std::fs::remove_file(&path.0);
        let listener = UnixListener::bind(&path.0).expect("bind");
        (path, listener)
    }
}

impl Drop for SockFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

pub fn connect_with_retry(path: &PathBuf) -> UnixStream {
    let started = Instant::now();
    loop {
        match UnixStream::connect(path) {
            Ok(s) => return s,
            Err(_) if started.elapsed() < Duration::from_secs(10) => {
                std::thread::sleep(Duration::from_millis(5))
            }
            Err(e) => panic!("connect {}: {e}", path.display()),
        }
    }
}

/// `accept`, failing the test when `child` exits first or does not connect within 30 s.
pub fn accept_from(listener: &UnixListener, child: &mut Child) -> UnixStream {
    listener
        .set_nonblocking(true)
        .expect("nonblocking listener");
    let started = Instant::now();
    loop {
        // Sampled before `accept`, so a peer that connected and then exited is still accepted.
        let exited = child.try_wait().expect("try_wait");
        match listener.accept() {
            Ok((sock, _)) => {
                sock.set_nonblocking(false).expect("blocking socket");
                return sock;
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if let Some(status) = exited {
                    panic!("peer exited before connecting: {status}");
                }
                if started.elapsed() > Duration::from_secs(30) {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("peer did not connect");
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(e) => panic!("accept: {e}"),
        }
    }
}

const CHILD_ENV: &str = "RSBINDER_FMQ_CHILD";
const SOCK_ENV: &str = "RSBINDER_FMQ_SOCK";

/// This test binary re-run as the child of `test_name`, told where the parent's socket is.
pub fn child_command(test_name: &str, sock: &PathBuf) -> Command {
    let mut cmd = Command::new(std::env::current_exe().expect("current_exe"));
    cmd.args(["--exact", test_name, "--nocapture", "--test-threads=1"])
        .env(CHILD_ENV, "1")
        .env(SOCK_ENV, sock);
    cmd
}

pub fn spawn_child(test_name: &str, sock: &PathBuf) -> Child {
    spawn(&mut child_command(test_name, sock))
}

/// Whether this process is a child made by [`child_command`].
pub fn is_child() -> bool {
    std::env::var_os(CHILD_ENV).is_some()
}

/// The child's connection to its parent's socket.
pub fn child_sock() -> UnixStream {
    let path: PathBuf = std::env::var_os(SOCK_ENV).unwrap().into();
    connect_with_retry(&path)
}

pub fn spawn(cmd: &mut Command) -> Child {
    cmd.stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn peer")
}

/// The peer's stdout once it exits; past the deadline it is killed and the test panics.
pub fn finish(child: Child) -> String {
    let (status, out) = finish_with_status(child);
    assert!(status.success(), "peer failed: {status}\n{out}");
    out
}

/// `finish` for a peer that is expected to fail: its exit status and its stdout.
pub fn finish_with_status(mut child: Child) -> (std::process::ExitStatus, String) {
    use std::io::Read;
    let started = Instant::now();
    let mut stdout = child.stdout.take().expect("piped stdout");
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        stdout.read_to_string(&mut s).expect("read peer stdout");
        s
    });
    loop {
        match child.try_wait().expect("try_wait") {
            Some(status) => return (status, reader.join().expect("stdout reader")),
            None if started.elapsed() > Duration::from_secs(30) => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("peer did not finish; a wait never woke");
            }
            None => std::thread::sleep(Duration::from_millis(10)),
        }
    }
}
