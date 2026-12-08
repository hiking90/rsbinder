// Copyright 2026 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! What the async tests of the ring path and of the calls path share: runtimes and a single poll.

use std::future::Future;
use std::pin::Pin;
use std::sync::mpsc;
use std::task::Poll;
use std::time::Duration;

use tokio::runtime::{Builder, Runtime};

/// A runtime of one worker thread.
pub(super) fn one_worker() -> Runtime {
    Builder::new_multi_thread()
        .worker_threads(1)
        .build()
        .expect("runtime")
}

/// A runtime whose blocking pool is full: its one thread is taken until the sender is used.
pub(super) fn a_full_blocking_pool() -> (Runtime, mpsc::Sender<()>) {
    let runtime = Builder::new_multi_thread()
        .worker_threads(1)
        .max_blocking_threads(1)
        .build()
        .expect("runtime");
    let (holding, held) = mpsc::channel();
    let (release, hold) = mpsc::channel::<()>();
    runtime.spawn_blocking(move || {
        holding.send(()).expect("the test waits");
        let _ = hold.recv_timeout(Duration::from_secs(30));
    });
    held.recv_timeout(Duration::from_secs(5))
        .expect("the pool's one thread is taken");
    (runtime, release)
}

/// Poll `future` once, from the task that awaits this; whether it is still pending.
pub(super) async fn pending_after_a_poll<F: Future>(mut future: Pin<&mut F>) -> bool {
    std::future::poll_fn(|cx| Poll::Ready(future.as_mut().poll(cx).is_pending())).await
}
