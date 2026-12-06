//! Names for the sockets the integration tests bind. Each test file is a crate of its own and
//! takes this with `mod common;`.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

/// `<pid>_<n>`: no two calls of one process give the same, and no two live processes share a
/// pid. A counter, not the clock: tests share tags, and macOS `SystemTime` is µs.
#[allow(dead_code)]
pub fn unique() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    format!("{}_{n}", std::process::id())
}

/// `<temp dir>/<stem>_<unique>.sock`, with nothing at it: an earlier process of this pid that
/// died may have left its file.
#[allow(dead_code)]
pub fn sock_path(stem: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("{stem}_{}.sock", unique()));
    let _ = std::fs::remove_file(&path);
    path
}
