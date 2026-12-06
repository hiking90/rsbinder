// Copyright 2026 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Helpers the integration tests and the probe binaries share.

use std::ffi::OsStr;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use rsbinder::observe::TxnContext;
use rsbinder::{Parcel, Parcelable, TransportCaps};

/// Spawns `reconnect_service` at `bin` with `args`, returned once it printed `ready` (registered).
pub fn spawn_reconnect_service(bin: impl AsRef<OsStr>, args: &[&str]) -> Child {
    let mut child = Command::new(bin)
        .args(args)
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn reconnect_service");
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .expect("read ready");
    assert_eq!(line.trim(), "ready");
    child
}

/// Up to `within` for `f`, asked every 10 ms; the last evaluation is the verdict.
pub fn eventually(within: Duration, mut f: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + within;
    while Instant::now() < end {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    f()
}

/// Writes `value` to a `Parcel` and reads it back.
pub fn round_trip<T>(value: &T) -> T
where
    T: Parcelable + Default,
{
    let mut parcel = Parcel::new();
    value.write_to_parcel(&mut parcel).unwrap();
    parcel.set_data_position(0);
    let mut back = T::default();
    back.read_from_parcel(&mut parcel).unwrap();
    back
}

/// What an observer saw of one transaction: the line `observer_probe` prints and
/// `tests/observer_rpc.rs` asserts, so the kernel and RPC halves compare field by field.
pub fn observer_line(ctx: &TxnContext<'_>, result: &rsbinder::Result<()>, tag: bool) -> String {
    format!(
        "{} oneway={} uid={} pid={} transport={} result={result:?} tag={}",
        ctx.method.unwrap_or("?"),
        ctx.is_oneway,
        ctx.calling_uid,
        ctx.calling_pid,
        if ctx.transport == TransportCaps::KERNEL {
            "kernel"
        } else {
            "rpc"
        },
        if tag { "some" } else { "none" },
    )
}

/// The payload byte at offset `i`; the C++ halves of the interop probes generate the same.
pub fn byte_at(i: usize) -> u8 {
    (i % 251) as u8
}

pub fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(byte_at).collect()
}

/// Order-sensitive sum over `bytes` at offset `off`, as the C++ halves compute it.
pub fn checksum_step(acc: u32, off: usize, bytes: &[u8]) -> u32 {
    bytes.iter().enumerate().fold(acc, |acc, (i, b)| {
        acc.wrapping_add(((off + i) as u32) ^ (*b as u32))
    })
}

pub fn checksum(bytes: &[u8]) -> u32 {
    checksum_step(0, 0, bytes)
}
