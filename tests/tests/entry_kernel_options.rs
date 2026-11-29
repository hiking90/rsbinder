// Copyright 2026 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Plan 10-0 §3.4 — a kernel option the process cannot honor is
//! [`StatusCode::BadValue`], not a warning; plan 17 K-12 — one it can
//! honor is applied.
//!
//! The driver and the receive mapping are fixed by whoever initializes the
//! process-wide `ProcessState` first; a later *different* value is refused.
//! The thread-pool ceiling is a driver setting that can change: a server's
//! `?threads=` or `ServeOptions::threads` that differs from the ceiling in
//! force is applied at `run` / `spawn` (`ProcessState::set_max_threads`),
//! and once the pool has started it may grow but not shrink.
//!
//! Order matters and the process is the fixture: the first `serve` here
//! decides the initial pool and the mapping for the whole binary, so every
//! case — the value already in force, a different one, the option omitted,
//! the pool started, and `ClientOptions::driver` — must run in one test, in
//! this order. A second test touching `ProcessState` would see whatever this
//! one left behind.
//!
//! Needs a real binder device (`/dev/binder`, Linux + binderfs or
//! Android). The first test needs no service manager, since nothing is
//! registered; the second checks what reaches one, so it needs a running
//! `rsb_hub` (the `local_gate.sh kernel` tier starts it). Hence
//! `#[ignore]`:
//!
//! ```text
//! cargo test -p tests --test entry_kernel_options -- --ignored --nocapture --test-threads=1
//! ```

#![cfg(any(target_os = "linux", target_os = "android", feature = "broker"))]

use rsbinder::entry::KernelEndpoint;
use rsbinder::{StatusCode, Uri};

#[test]
#[ignore = "requires kernel binder (/dev/binder); run on REMOTE_LINUX/emulator"]
fn a_kernel_option_the_process_cannot_honor_is_refused() {
    // First in the process: this one decides the pool size. Only the check at `serve` is tested.
    let _ = rsbinder::serve(KernelEndpoint::default().with_threads(4))
        .expect("the first serve initializes ProcessState");

    let ps = rsbinder::ProcessState::as_self();
    assert_eq!(ps.max_threads(), 4, "the first serve sized the pool");

    // Asking again for what is already true is not an error — the caller
    // gets exactly what it asked for.
    let _ = rsbinder::serve(KernelEndpoint::default().with_threads(4))
        .expect("the same value must be accepted");

    // A different value is applied where the server starts, not where it is assembled.
    let pending = rsbinder::serve(KernelEndpoint::default().with_threads(6))
        .expect("a different thread count is no longer refused at serve");
    assert_eq!(ps.max_threads(), 4, "serve alone changes nothing");
    drop(pending);

    // Omitting the option asks for nothing, so it always succeeds — this
    // is what keeps a second server in the same process working.
    let _ = rsbinder::serve(Uri::kernel()).expect("no thread count asks for nothing");

    // The URI and `ServeOptions` name one setting: two different values are refused.
    assert_eq!(
        rsbinder::serve(KernelEndpoint::default().with_threads(6))
            .expect("serve")
            .with(|o| o.threads = Some(8))
            .spawn()
            .err(),
        Some(StatusCode::BadValue),
        "`?threads=` and ServeOptions::threads must not disagree"
    );
    assert_eq!(ps.max_threads(), 4, "a refused start applies nothing");

    // `ServeOptions::threads` at `spawn`: applied, and this spawn starts the pool.
    let _kernel = rsbinder::serve(Uri::kernel())
        .expect("serve")
        .with(|o| o.threads = Some(8))
        .spawn()
        .expect("a different thread count is applied at spawn");
    assert_eq!(
        ps.max_threads(),
        8,
        "ServeOptions::threads reached the driver"
    );

    // The pool is running now: it may grow, through `?threads=` as well ...
    let _kernel = rsbinder::serve(KernelEndpoint::default().with_threads(10))
        .expect("serve")
        .spawn()
        .expect("growing a started pool is allowed");
    assert_eq!(ps.max_threads(), 10, "`?threads=` is applied at spawn too");

    // ... but not shrink (AOSP `setThreadPoolMaxThreadCount` aborts on that).
    assert_eq!(
        rsbinder::serve(Uri::kernel())
            .expect("serve")
            .with(|o| o.threads = Some(2))
            .spawn()
            .err(),
        Some(StatusCode::InvalidOperation),
        "a started pool cannot be shrunk"
    );
    assert_eq!(ps.max_threads(), 10, "a refused shrink leaves the ceiling");
    assert_eq!(ps.set_max_threads(2), Err(StatusCode::InvalidOperation));

    // And the client half shares the one check.
    assert_eq!(
        rsbinder::Client::open_with(Uri::kernel(), |o, _| {
            o.driver = Some("/dev/definitely-not-the-binder-in-use".into())
        })
        .err(),
        Some(StatusCode::BadValue),
        "a different driver must be refused on the client path too"
    );

    // Plan 10-1 AC-1.3: the receive mapping joins the same rule. It is
    // fixed by the same first `serve` above, which asked for the default.
    let in_force = rsbinder::ProcessState::as_self().mmap_size();
    assert_eq!(
        in_force,
        rsbinder::ProcessState::default_mmap_size(),
        "the first serve carried no `?mmap=`, so the default is what it mapped"
    );
    let _ = rsbinder::serve(KernelEndpoint::default().with_mmap_size(in_force))
        .expect("the size already in force must be accepted");
    assert_eq!(
        rsbinder::serve(KernelEndpoint::default().with_mmap_size(rsbinder::MAX_BINDER_MMAP_SIZE))
            .err(),
        Some(StatusCode::BadValue),
        "a different mapping size cannot be applied to a process that already mapped one"
    );
    // A size outside the range comes back as the same `BadValue`. It
    // does not tell the range check apart from the mismatch check —
    // that would need a size that is in force *and* out of range, which
    // this process cannot produce; the range and rounding contract is
    // covered by the unit tests in `process_state.rs`.
    assert_eq!(
        rsbinder::serve(KernelEndpoint::default().with_mmap_size(1)).err(),
        Some(StatusCode::BadValue),
        "below the floor must be refused"
    );
    assert_eq!(
        rsbinder::serve(
            KernelEndpoint::default().with_mmap_size(rsbinder::MAX_BINDER_MMAP_SIZE + 1)
        )
        .err(),
        Some(StatusCode::BadValue),
        "above the driver's silent 4 MB clamp must be refused, not clamped"
    );
    assert_eq!(
        rsbinder::serve(Uri::kernel())
            .expect("serve")
            .with(|o| o.mmap_size = Some(rsbinder::MAX_BINDER_MMAP_SIZE))
            .spawn()
            .err(),
        Some(StatusCode::BadValue),
        "ServeOptions::mmap_size must follow the same rule as `?mmap=`"
    );
    assert_eq!(
        rsbinder::Client::open_with(Uri::kernel(), |o, _| {
            o.mmap_size = Some(rsbinder::MAX_BINDER_MMAP_SIZE)
        })
        .err(),
        Some(StatusCode::BadValue),
        "and so must ClientOptions::mmap_size"
    );
    rsbinder::Client::open_with(Uri::kernel(), |o, _| o.mmap_size = Some(in_force))
        .expect("the size already in force must be accepted on the client path too");
}

/// A kernel server registers its names at `spawn`, after the options are checked.
#[test]
#[ignore = "requires kernel binder (/dev/binder) and a running service manager (rsb_hub)"]
fn a_kernel_server_registers_nothing_until_it_starts() {
    let name = format!("rsb.entry.optfail.{}", std::process::id());
    let svc = || rsbinder::Interface::as_binder(&rsbinder::Binder::new(Inert));

    // An option the kernel cannot honor fails the start, and the name never reaches the hub.
    let err = rsbinder::serve(Uri::kernel())
        .expect("serve")
        .add(&name, svc())
        .expect("add only queues the name")
        .with(|o| o.idle_timeout = Some(std::time::Duration::from_secs(1)))
        .spawn()
        .err();
    assert_eq!(err, Some(StatusCode::BadValue), "idle_timeout is RPC-only");
    assert!(
        rsbinder::hub::check_service(&name).is_none(),
        "a server that failed to start must not leave {name} registered without a thread pool"
    );

    // A name the service manager refuses is reported by `spawn`, where it is registered.
    let refused = rsbinder::serve(Uri::kernel())
        .expect("serve")
        .add("no spaces allowed", svc())
        .expect("add only queues the name; the service manager has not seen it yet")
        .spawn();
    assert!(refused.is_err(), "an invalid name must fail the start");
}

struct Inert;

impl rsbinder::Interface for Inert {}

impl rsbinder::Remotable for Inert {
    fn descriptor() -> &'static str {
        "rsb.entry.Inert"
    }

    fn on_transact(
        &self,
        _code: rsbinder::TransactionCode,
        _reader: &mut rsbinder::Parcel,
        _reply: &mut rsbinder::Parcel,
    ) -> rsbinder::Result<()> {
        Err(StatusCode::UnknownTransaction)
    }

    fn on_dump(&self, _writer: &mut dyn std::io::Write, _args: &[String]) -> rsbinder::Result<()> {
        Ok(())
    }
}
