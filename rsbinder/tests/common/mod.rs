//! What the RPC integration tests share: socket names, a poll, and the proxy plumbing of a
//! hand-written stub. Each test file is a crate of its own and takes this with `mod common;`.

#![allow(dead_code, reason = "each test binary uses a subset")]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rsbinder::rpc::{RpcError, RpcProxy, RpcTransport};
use rsbinder::{Endpoint, Parcel, SIBinder, Status, StatusCode, Uri};

/// `<pid>_<n>`: no two calls of one process give the same, and no two live processes share a
/// pid. A counter, not the clock: tests share tags, and macOS `SystemTime` is µs.
pub fn unique() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    format!("{}_{n}", std::process::id())
}

/// `<temp dir>/<stem>_<unique>.sock`, with nothing at it: an earlier process of this pid that
/// died may have left its file.
pub fn sock_path(stem: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("{stem}_{}.sock", unique()));
    let _ = std::fs::remove_file(&path);
    path
}

/// A [`sock_path`] that unlinks itself on drop, even after a failed assertion.
pub struct SockPath(PathBuf);

impl SockPath {
    pub fn new(stem: &str) -> Self {
        SockPath(sock_path(stem))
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

/// Up to `within` for `f`, asked every 5 ms; the last evaluation is the verdict.
pub fn poll_until(within: Duration, mut f: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + within;
    while Instant::now() < end {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    f()
}

/// `n` bytes of `t`, as many reads as they take: `EndOfStream` before the first, `Truncated` after.
pub fn recv_exact(t: &dyn RpcTransport, n: usize) -> Result<Vec<u8>, RpcError> {
    let mut buf = vec![0u8; n];
    let mut got = 0;
    while got < n {
        match t.recv_raw(&mut buf[got..])? {
            0 if got == 0 => return Err(RpcError::EndOfStream),
            0 => return Err(RpcError::Truncated),
            read => got += read,
        }
    }
    Ok(buf)
}

/// The `RpcProxy` behind a binder received over a session.
pub fn rpc_of(b: &SIBinder) -> &RpcProxy {
    (**b).as_any().downcast_ref::<RpcProxy>().expect("RpcProxy")
}

/// Reads the `Status` a hand-written stub puts first in its reply.
pub fn read_status(reply: &mut Parcel) -> rsbinder::Result<()> {
    let st: Status = reply.read()?;
    if st.is_ok() {
        Ok(())
    } else {
        Err(StatusCode::from(st))
    }
}
