// Copyright 2026 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Helpers the integration tests and the probe binaries share.

use std::ffi::{OsStr, OsString};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rsbinder::observe::TxnContext;
use rsbinder::{Endpoint, Parcel, Parcelable, ProcessState, SIBinder, TransportCaps, Uri};

/// A child process, killed and reaped on drop.
pub struct KillOnDrop(pub Child);

impl KillOnDrop {
    pub fn kill(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        self.kill();
    }
}

/// An `rsb_hub` of the test's own under `policy/permissive.toml`, up within `within`.
///
/// `RSB_HUB_BIN` replaces the binary, this workspace's `target/debug/rsb_hub` by default.
pub fn spawn_hub(within: Duration) -> KillOnDrop {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let bin = std::env::var_os("RSB_HUB_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| manifest.join("../target/debug/rsb_hub"));
    let child = Command::new(&bin)
        .arg("--config")
        .arg(manifest.join("policy/permissive.toml"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap_or_else(|e| panic!("spawn {}: {e}", bin.display()));
    let hub = KillOnDrop(child);
    // Up once it answers a lookup as the context manager.
    let answers = || {
        rsbinder::hub::default()
            .and_then(|sm| {
                sm.try_get_service("none")
                    .map_err(rsbinder::StatusCode::from)
            })
            .is_ok()
    };
    assert!(eventually(within, answers), "rsb_hub did not come up");
    hub
}

/// Spawns `reconnect_service` at `bin` with `args`, returned once it printed `ready` (registered).
pub fn spawn_reconnect_service(bin: impl AsRef<OsStr>, args: &[&str]) -> KillOnDrop {
    let mut child = KillOnDrop(
        Command::new(bin)
            .args(args)
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn reconnect_service"),
    );
    let mut line = String::new();
    BufReader::new(child.0.stdout.take().unwrap())
        .read_line(&mut line)
        .expect("read ready");
    assert_eq!(line.trim(), "ready");
    child
}

/// The `reconnect_service` binary: `built`, unless `RSB_RECONNECT_SERVICE` names one (on a device).
pub fn reconnect_service_bin(built: &str) -> OsString {
    std::env::var_os("RSB_RECONNECT_SERVICE").unwrap_or_else(|| built.into())
}

/// Android 10's C service manager takes no registrations; a test that watches through one skips.
pub fn registrations_supported() -> bool {
    let supported = rsbinder::sdk_at_least(30);
    if !supported {
        println!("skipped: Android 10's service manager has no registerForNotifications");
    }
    supported
}

/// `<temp dir>/<stem>_<pid>_<n>.sock`, with nothing at it, unlinked again on drop.
pub struct SockPath(PathBuf);

impl SockPath {
    /// A counter, not the clock: tests share stems, and macOS `SystemTime` is µs.
    pub fn new(stem: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("{stem}_{}_{n}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        SockPath(path)
    }

    /// `path` as the caller named it, unlinked on drop.
    pub fn at(path: PathBuf) -> Self {
        SockPath(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    pub fn endpoint(&self) -> Endpoint {
        Endpoint::unix(&self.0)
    }

    pub fn uri(&self) -> Uri {
        Uri::new(self.endpoint())
    }
}

impl Drop for SockPath {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Serves `binder` as `name` for good; `SERVING <name>` is flushed, as a script reads it by pipe.
pub fn serve_kernel(name: &str, binder: SIBinder) -> rsbinder::Result<()> {
    let _server = rsbinder::serve(Uri::kernel())?.add(name, binder)?.spawn()?;
    println!("SERVING {name}");
    std::io::stdout().flush().ok();
    ProcessState::join_thread_pool()
}

/// Serves `root` on `server_t` while `body` runs on a client over `client_t`, then joins the server.
#[cfg(feature = "rpc")]
pub fn with_served_pair(
    root: SIBinder,
    server_t: Box<dyn rsbinder::rpc::RpcTransport>,
    client_t: Box<dyn rsbinder::rpc::RpcTransport>,
    body: impl FnOnce(&rsbinder::rpc::RpcSession),
) {
    use rsbinder::rpc::{AddressSpace, RpcSession};

    let server = RpcSession::new(server_t, AddressSpace::Acceptor).expect("RpcSession::new");
    server.set_root(root).expect("set_root");
    let server_for_thread = server.clone();
    let handle = std::thread::spawn(move || {
        let _ = server_for_thread.serve_blocking();
    });

    {
        let client = RpcSession::new(client_t, AddressSpace::Initiator).expect("RpcSession::new");
        body(&client);
    }

    handle.join().expect("server thread");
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
