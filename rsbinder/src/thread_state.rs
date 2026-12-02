// Copyright 2022 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

/*
 * Copyright (C) 2020 The Android Open Source Project
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *      http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

//! Thread-local binder state management.
//!
//! This module manages the per-thread state for binder operations, including
//! transaction context, reference counting, and communication with the binder driver.
//! Each thread participating in binder IPC maintains its own state through this module.
//!
//! # Borrow-Discipline Invariant (R1)
//!
//! `THREAD_STATE` and `BINDER_DEREFS` are `RefCell`s. Their `borrow*()` guards
//! must NOT be held across calls that may re-borrow either cell. The set of
//! calls that may re-borrow includes:
//!
//!   - User-code entry points: `Transactable::transact`, `Inner<T>::drop`
//!     (invoked via `deref_native_kernel`), and
//!     `DeathRecipient::binder_died`.
//!   - Other functions in this module that take a borrow at some point:
//!     `transact`, `wait_for_response`, `flush_commands`, `flush_if_needed`,
//!     `queue_cmd` and the commands it queues (`inc_strong_handle`,
//!     `dec_strong_handle`, `dec_weak_handle`, `free_buffer`, the two
//!     `clear_*_notification`), `send_flushed` and the requests it sends
//!     (`send_weak_pin`, `send_death_request`, `send_freeze_request`), and
//!     `process_pending_derefs`. `queue_cmd`'s `build` closure only writes into
//!     the borrowed `out_parcel`; every flush comes after the borrow ends.
//!     `kernel_transaction`'s `read` closure runs under a shared borrow and
//!     reads fields of the transaction, nothing more.
//!
//! Violation manifests as a `RefCell` panic ("already borrowed" /
//! "already mutably borrowed"). Binder's nested-IPC protocol means user
//! callbacks routinely make outgoing binder calls from inside an incoming
//! `BR_TRANSACTION`, so this is not a theoretical concern.
//!
//! The RPC stack's thread-locals are bound by the same rule:
//! `rpc::session::DRIVING` (the nested-call recursion marker) and
//! `RPC_CALLING` (below) both live across user callbacks — `rpc_transact`,
//! `binder_died` — and every access copies its value out inside `with`,
//! holding no guard across the callout. `RPC_CALLING_CAPS` (below) lives
//! across the same callbacks but is outside R1 entirely: it is a `Cell`, so
//! `get`/`set` copy a `Copy` value out with no borrow guard to hold in the
//! first place.
//!
//! ## Patterns to satisfy R1
//!
//! - **P2 — Minimal scope**: scope each borrow as tightly as "read value →
//!   process → write value". Drop the borrow before calling out, then
//!   re-acquire a fresh borrow afterwards. Don't span the entire function
//!   body inside one `borrow_mut()`.
//! - **P3 — Stack-save**: when a user callback is about to be invoked, save
//!   and restore logical state (e.g. `transaction`) via local variables on
//!   the call stack, not via persisted `RefCell` borrows. Persisting state
//!   in a `RefCell` borrow across a callback risks dragging the borrow into
//!   re-entrant code.
//!
//! `process_pending_derefs` applies P2 explicitly; see below.
//!
//! ## R1 at specific call sites
//!
//! - **`process_pending_derefs`** is called with no `THREAD_STATE` or
//!   `BINDER_DEREFS` borrow held. Each `deref_native_kernel(id)` may, when an
//!   entry's counters both reach zero, reach `remove_entry_if_zero`, which
//!   drops the canonical `Arc<dyn IBinder>` and runs the user's
//!   `Inner<T>::drop` synchronously. A user destructor that makes an outgoing
//!   synchronous call goes `wait_for_response` → `talk_with_driver` →
//!   `execute_command`, whose `BR_RELEASE` / `BR_DECREFS` arms push into
//!   `BINDER_DEREFS` through a fresh `borrow_mut()`. The function therefore
//!   alternates: take the borrow, take the whole weak queue (or pop one strong
//!   id), release the borrow, dispatch outside it. Re-entrant pushes land in
//!   a fresh borrow and the outer loop picks them up on its next iteration;
//!   do not hoist the borrow out of the loop. Order matches libbinder: all
//!   weak derefs drain before the next strong one is dispatched, so a weak
//!   deref queued by a strong-deref destructor runs ahead of the next pending
//!   strong; each queue is FIFO (`VecDeque::pop_front` / `mem::take`).
//! - **`dispatch_kernel_observed`** is called with no `THREAD_STATE` or
//!   `BINDER_DEREFS` borrow held: `Transactable::transact` is user code that
//!   may make nested binder calls into this module.
//! - **`binder::local_transact`** (the in-process transport of a generated
//!   proxy over a local binder) calls `Transactable::transact` with no borrow
//!   held. `LocalCallGuard` saves the caller's strict-mode policy, work source
//!   and in-process frame as values in the guard on the stack (P3) and writes
//!   them back on drop, each under its own short borrow. The request parcel is
//!   dropped after the guard, outside any borrow, because a binder it holds
//!   may run a user `Inner<T>::drop`.
//! - **`write_read_once`**, the round trip of `talk_with_driver`, holds a
//!   mutable `THREAD_STATE` borrow across the
//!   `BINDER_WRITE_READ` ioctl: the ioctl reads `out_parcel`'s bytes and
//!   fills `in_parcel`'s buffer, both lent as slices out of that borrow. This
//!   is sound only because the ioctl does not re-enter Rust on the same
//!   thread (the kernel queues incoming work and returns). EINTR /
//!   signal-safety / cancellation handling or any same-thread Rust callback
//!   added at this point breaks that property and turns the borrow into an
//!   R1 violation; the fix then is to move both buffers and a clone of the
//!   `Arc<File>` out under a short borrow, and put the buffers back after the
//!   syscall.
//!
//! # RPC calling context
//!
//! The kernel calling identity lives in `THREAD_STATE.transaction`, but
//! `ThreadState::new()` eagerly pulls `ProcessState::as_self()`, which
//! **panics in a pure-RPC process** (no kernel binder). The RPC dispatch path
//! therefore must not touch `THREAD_STATE`. Instead it stamps the caller into
//! the separate, `ProcessState`-independent `RPC_CALLING` thread-local for the
//! duration of one RPC `on_transact`, and the public calling-identity
//! accessors consult it *first*, so they work in a pure-RPC process and never
//! force the kernel thread-local (Plan 2-16 Phase B).
//!
//! The cell holds an `Arc<PeerIdentity>` — the full peer, so handler-side
//! authorization can see the uid *and* the certificate/vsock identity. It is
//! borrowed only momentarily (clone-out) and never across the user handler:
//! set → run handler → restore, so R1 holds by construction. The `Arc` keeps
//! the per-dispatch and oneway-drain installs cheap.
//!
//! `RPC_CALLING_CAPS` holds the dispatching session's `TransportCaps`,
//! installed by the same guard. It is a separate cell rather than a field
//! beside the peer for two reasons: `Caller::Rpc(PeerIdentity)` is a public
//! tuple variant, so widening it would break every `match` on it; and caps are
//! a `Copy` `u32` that a `Cell` returns without a borrow, so reading them
//! cannot hold anything across a user callback. The caps are a snapshot taken
//! when the transaction was dispatched: the session can gain or lose a
//! connection while the handler runs, and the handler still sees what the
//! call arrived over.
//!
//! `RpcCallingGuard::install` stamps both cells around one RPC dispatch and
//! restores their previous values on drop, so nested dispatches nest, unwind
//! included. `RpcCallingGuard::suspend` clears them wherever the kernel driver
//! makes this thread run user code. A thread parked in `wait_for_response`
//! executes whatever the driver returns, so an RPC handler that makes an
//! outgoing kernel call can have driver-initiated user code run inside it, and
//! that code's caller is not the RPC peer. With the cells left installed every
//! calling-identity accessor would answer for the suspended RPC peer
//! (`calling_caps` would report the RPC session's caps for a caller that has
//! all of them).
//!
//! # Calling-identity token
//!
//! `clear_calling_identity` returns the 64-bit token of AOSP
//! `packCallingIdentity` (`IPCThreadState.cpp:498-511`), bit for bit:
//!
//! ```text
//! 32b      |        1b         |         1b            |        30b
//! uid      | pid sign bit      | hasExplicitIdentity   | pid (rest)
//! ```
//!
//! `hasExplicitIdentity` sits in the second-highest bit of the low half so a
//! negative pid (top sign bit) still round-trips. Tokens never go on the wire;
//! the AOSP layout keeps `clear`/`restore` tokens comparable across
//! implementations and lets AOSP tests against the bit pattern pass. The pid
//! window is 30 bits plus sign: a value such as `i32::MIN`, which overlaps the
//! `hasExplicitIdentity` bit, is outside it.
//!
//! `TransactionState::has_explicit_identity` is AOSP `mHasExplicitIdentity`:
//! `true` after `clear_calling_identity()` has replaced the kernel-delivered
//! `calling_uid`/`calling_pid` with this process's own, and reset to `false`
//! on every incoming `BR_TRANSACTION` (`IPCThreadState.cpp:1141`,
//! `mHasExplicitIdentity = false`).
//!
//! # Thread exit
//!
//! `ThreadExitGuard` is AOSP `IPCThreadState::threadDestructor`: when a thread
//! that talked to the driver ends, it flushes what is still queued and sends
//! `BINDER_THREAD_EXIT`. Without it the kernel keeps the thread's
//! `binder_thread` until the fd closes, and a recycled tid inherits it. The
//! guard is armed from `talk_with_driver`, the one function every driver
//! round trip goes through, so every thread that touched the driver gets
//! exactly one.
//!
//! What a TLS destructor that runs after `THREAD_STATE`'s finds follows from
//! how the target builds `thread_local!`. With native TLS (Linux) the cell
//! stays torn down: `queue_cmd` writes a `fallback` command to the driver
//! directly and refuses any other with `InvalidOperation`. Its `build` only
//! writes. A command taken back with nothing sent, as an `inc_*` is, does not
//! fall back: a count it raised alone would let the matching decrement take
//! another holder's. With pthread keys (Android) a key is empty again once its
//! destructor returns, so that destructor gets a new `ThreadState`, which
//! queues and flushes as any other, and `talk_with_driver` arms the guard
//! again if it has run; only `ThreadState`'s own drop finds the cell torn down.
//!
//! # Dispatch notes
//!
//! - **`TF_STATUS_CODE` reply carrying 0.** AOSP
//!   `IPCThreadState::waitForResponse` ends the status-code branch with an
//!   unconditional `goto finish` (`return err`, even for `NO_ERROR`), so such
//!   a reply yields a successful empty reply and never loops.
//!   `wait_for_response` returns an empty `Parcel` to match; falling through
//!   would re-enter its loop and block in `talk_with_driver` waiting for a
//!   command a conforming peer never sends, hanging (possibly the main
//!   thread) on a malformed or hostile reply.
//! - **Native target lifetime.** For a `BR_TRANSACTION` to a local binder,
//!   `target.ptr` is the process-monotonic id assigned by `publish_native`.
//!   It is resolved via the sidecar table (read-only, no count change); the
//!   table keeps `Inner<T>` alive while the entry exists, and the `SIBinder`
//!   built from the returned `Arc` keeps it alive for the dispatch.
//! - **Reply path containment.** The saved transaction state is restored on
//!   every exit (an `Err` or panic must not leak it into the next command):
//!   `TransactionFrame` holds it and restores it on drop, so a panic outside
//!   every catch (the arm's last drop of a native, which runs its `Drop`)
//!   restores it too. Only the arm in `execute_command` makes one, already
//!   inside `THREAD_STATE.with`, so the cell outlives it; the restore takes a
//!   fresh borrow and, if one is still out, logs instead of panicking, which
//!   during an unwind would abort. A panic from the reply flush/await —
//!   `talk_with_driver` or a nested dispatch; OOM aborts and is not
//!   catchable — is caught rather than unwinding the worker loop (as
//!   `binder::run_handler` does; a dropped reply reaches a sync caller as
//!   `BR_DEAD_REPLY`). The `unflushed_mark` is taken outside `catch_unwind`
//!   so the panic arm can rewind to it too. That arm rewinds only this
//!   transaction's bytes: truncating the whole
//!   `out_parcel` would also drop a `BC_FREE_BUFFER` queued earlier by a
//!   nested call — which `flush_if_needed` never flushes on a looper thread —
//!   and the kernel would never reclaim that transaction buffer. It does not
//!   `retry_flush` either: the panic may have come from `talk_with_driver`,
//!   and a re-entry would unwind outside the `catch_unwind`.
//! - **Call restriction before queuing.** `transact` enforces
//!   `CallRestriction` *before* queuing `BC_TRANSACTION`.
//!   `write_transaction_data` records raw pointers into the caller's `data`;
//!   if the `FatalIfNotOneway` `panic!` unwinds instead of aborting (it is
//!   reachable under `run_handler`'s `catch_unwind` for a nested
//!   sync call, and under tokio's `spawn_blocking` panic capture), a completed
//!   `BC_TRANSACTION` with dangling pointers would stay in `out_parcel` and be
//!   flushed later — a cross-process use-after-free. AOSP checks *after*
//!   queuing, but its `LOG_ALWAYS_FATAL` aborts, so its queued command is
//!   never flushed.
//! - **Rewinding unflushed commands.** When a transact or reply fails,
//!   `discard_unflushed_commands` rewinds `out_parcel` to the `queued_at` mark
//!   taken by `unflushed_mark`: the command there points into memory the
//!   caller is about to release. `out_flush_epoch` is bumped each time the
//!   driver consumes `out_parcel`, so the mark tells "my command is still
//!   queued" from "consumed, and the buffer refilled since"; only the former
//!   is rewound. With `retry_flush` (`BC_REPLY` only) one more flush is tried
//!   first, so a transient failure does not cost the peer its reply. A retried
//!   `BC_TRANSACTION` would instead leave a two-way call in flight whose
//!   `BR_REPLY` the next `transact` would take. `send_flushed` uses the same
//!   mark for a command it sends alone (a death or freeze request, the proxy
//!   cache's `BC_INCREFS`): one the driver never consumed is rewound and
//!   reported as not sent, so the caller owes no undo; one it consumed counts
//!   as sent even when the ioctl failed, and the caller's undo (a pin's
//!   `BC_DECREFS`, a registry's clear) keeps the count right.
//! - **Handler panics.** `binder::run_handler`, which the RPC server's
//!   dispatch calls too, catches a panic from `Transactable::transact`,
//!   discards the partial reply, and returns `StatusCode::Unknown`, so the
//!   `BR_TRANSACTION` reply path sends the client a deterministic error reply
//!   instead of leaving it waiting for `BR_REPLY`. This mirrors the guard
//!   around `DeathRecipient` callbacks in `death::DeathRecipients::dispatch`;
//!   the `Transactable` trait doc states the full guarantee.
//! - **Dead-binder handshake.** For `BR_DEAD_BINDER`,
//!   `drive_dead_binder_handshake` runs three phases: `obituary` (the user
//!   callbacks), `queue_done` (write `BC_DEAD_BINDER_DONE`), and `flush`
//!   (`finish_obituary`). The kernel holds the death's
//!   `BR_CLEAR_DEATH_NOTIFICATION_DONE`, and with it the pin release that
//!   waits for it, until `BC_DEAD_BINDER_DONE` arrives, so both of the last
//!   two run whatever the obituary returned. The obituary error takes
//!   priority over the flush error, which is logged so it is not lost when
//!   both fail. A `queue_done` failure (only when `out_parcel` is unhealthy,
//!   e.g. OOM) skips `flush`; the next ioctl on this thread fails anyway.
//!   A panic in `obituary` is caught, as in the frozen handshake below, and
//!   the done is still queued; `flush` is skipped, since the panic may have
//!   come from `talk_with_driver` and a re-entry would unwind outside the
//!   catch. The looper's next round trip, or `ThreadExitGuard`, writes the
//!   done; AOSP queues it after `sendObituary` without a flush
//!   (`IPCThreadState.cpp:1635`).
//! - **Frozen-binder handshake.** For `BR_FROZEN_BINDER`,
//!   `drive_frozen_binder_handshake` runs `notify` (the callbacks) and then
//!   queues `BC_FREEZE_NOTIFICATION_DONE` whatever `notify` did, panic
//!   included, as AOSP queues it unconditionally (`IPCThreadState.cpp:1647-1659`).
//!   The kernel sends no further notification for the registration, and holds
//!   its clear-done, until the done arrives, and refuses a second done for one
//!   notification (`freeze` module doc). The done is not flushed there: the
//!   looper's next `talk_with_driver` writes it.
//! - **Refused commands.** A `BINDER_WRITE_READ` that fails or stops short
//!   reports `write_consumed`, and which command that offset names depends on
//!   how the driver stopped (android17-6.18 `binder_thread_write`). A command
//!   the driver rejects with an error returns before `consumed` is updated, so
//!   the command starting at `write_consumed` is the rejected one. A short
//!   write without an error comes from a command that set the thread's
//!   `return_error` (a failed `BC_TRANSACTION` / `BC_REPLY`, or a
//!   `BC_REQUEST_DEATH_NOTIFICATION` whose allocation failed): the driver
//!   advances `consumed` past it and then leaves the loop, so the failed
//!   command is the one *ending* at `write_consumed`. `describe_refused_command`
//!   finds that one by walking the stream from offset 0, `4 + _IOC_SIZE(cmd)`
//!   bytes per command (every `BC_*` code is `_IOW`-encoded with its payload
//!   size). It names the command because the usual causes are caller bugs the
//!   errno alone cannot tell apart: a refcount underflow from an over-released
//!   proxy (`BC_RELEASE` / `BC_DECREFS`), or a `BC_FREE_BUFFER` for a buffer
//!   already returned. An error with `write_consumed` past 0 and short of the
//!   end aborts like a short write: the commands before the refused one were
//!   applied, so resending them repeats a `BC_FREE_BUFFER` or refcount change,
//!   and dropping them would shift the offsets `unflushed_mark` handed out.
//!   With the whole buffer consumed no command is left to send again (on the
//!   driver the error then comes from the read side; on a broker also from a
//!   connection lost while writing): `out_parcel` is emptied as on success
//!   and the errno is returned. With
//!   `write_consumed` at 0 the errno is returned with `out_parcel` kept. AOSP
//!   `talkWithDriver` (android-17.0.0_r1 `IPCThreadState.cpp:1358-1362`, same
//!   in 16.0.0_r4) returns every errno with `mOut` as is and resends all of it
//!   on the next call, applied commands included; only its short write without
//!   an errno is fatal (`:1333-1340`). `send_flushed` flushes what is
//!   already queued before it writes a death or freeze request, so the request
//!   goes out alone and a refusal returns its errno instead of aborting: C
//!   drivers before `ca63c66935b9` refuse a freeze request on a dead node.
//! - **Driver errors.** Which errors end a wait follows AOSP `waitForResponse`
//!   and `executeCommand`. A `BINDER_WRITE_READ` errno other than EINTR
//!   (retried with `bwr` kept, as `:1296-1320`) ends `wait_for_response` with
//!   that errno (`:1159`). So does an `execute_command` error (`:1228-1230`):
//!   `BR_ERROR`, `BR_FINISHED`, an unknown command, or a truncated
//!   `in_parcel`. A failed or panicked reply to a nested `BR_TRANSACTION` and a
//!   failed `BR_DEAD_BINDER` handshake are logged, not returned, as AOSP
//!   (`sendReply` result, `:1583-1589`; `BR_DEAD_BINDER`, `:1631-1638`), so
//!   they neither end an outer wait nor take a looper thread out of the pool.
//!   On a broker (feature `broker`) a thread can lose its connection, and
//!   with it every call the broker held for the thread, which the driver
//!   never does to a thread: a wait that finds the thread's count of lost
//!   connections changed ends with `DeadObject`, whichever call found the
//!   connection closed. A looper stays in the pool on a new connection after
//!   a turn of its loop (`get_and_execute_command`) that failed with a
//!   connection lost, and leaves on the second such turn in a row: a turn
//!   that returned `Ok` starts the count again, whether or not a connection
//!   was lost during it, and a turn that failed with none lost is not counted.
//!   `talk_with_driver` empties `in_parcel` when its round trip lost the
//!   connection: the commands still unread there were sent to the broker's
//!   thread behind that connection, which is gone, so none of them is run or
//!   taken as the answer to a later call, and the buffers of the calls and
//!   replies among them are freed. A `BR_CLEAR_DEATH_NOTIFICATION_DONE`
//!   among them still reaches `ProcessState::death_clear_done`: it answers
//!   for the process's ledger of clears, not for the thread, and the broker
//!   has done the clear. It is not run there, since the round trip may be a
//!   flush under the death lock: its handle is listed
//!   (`ProcessState::owe_death_clears`) and the clear-done runs after the
//!   next read of any thread (`read_from_driver`) or before the next
//!   `link_to_death`, whichever is first. The reply of a handler whose call came on
//!   a lost connection is refused by the broker's side of this crate
//!   (`BR_FAILED_REPLY`) and logged like any failed reply. The `retry_flush`
//!   of a reply is a write that no wait follows: on a broker the completion
//!   or failure made for it on this crate's side is dropped with that flush
//!   (`broker_driver::unwaited`), where the driver's comes at the next read.
//!   A nested handler's own failed outgoing call reaches its caller only
//!   through the reply status. AOSP has the same residual window: when an
//!   errno ends the wait of a two-way `transact` whose `BC_TRANSACTION` the
//!   driver already consumed — in the failed ioctl itself, or in an earlier
//!   one before a read-only ioctl failed — the call stays on the kernel's
//!   transaction stack and its `BR_REPLY` (after its `BR_TRANSACTION_COMPLETE`
//!   if the failed ioctl sent it) arrives at this thread's next wait.
//!   A two-way `transact` returns it as its own reply; a oneway `transact` or
//!   a reply wait frees it and keeps waiting, where AOSP aborts on
//!   "Unexpected BR_REPLY" (`:1209`).

use log::error;
use std::backtrace::Backtrace;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::VecDeque;
use std::ffi::CString;
use std::fmt::Debug;
use std::fs::File;
use std::sync::{atomic::Ordering, Arc};

use crate::{
    binder::*,
    command_stream::CommandStream,
    error::*,
    parcel::*,
    process_state::*,
    sys::*,
    transaction_data::{TransactionData, TransactionDataSecctx},
};

// R1 (module doc): no borrow of these cells across a call that may re-borrow them.
thread_local! {
    static THREAD_STATE: RefCell<ThreadState> = RefCell::new(ThreadState::new());
    static BINDER_DEREFS: RefCell<BinderDerefs> = RefCell::new(BinderDerefs::new());
    // Apart from `THREAD_STATE`: `ThreadState`'s own Drop could not reach `THREAD_STATE.with`.
    static THREAD_EXIT_GUARD: OnceCell<ThreadExitGuard> = const { OnceCell::new() };
}

/// AOSP `threadDestructor`: flush, then `BINDER_THREAD_EXIT`; see module doc "Thread exit".
struct ThreadExitGuard {
    driver: Arc<File>,
}

impl Drop for ThreadExitGuard {
    fn drop(&mut self) {
        // TLS destruction order is unspecified; `THREAD_STATE` may already be gone.
        if let Err(e) = flush_commands_if_alive() {
            log::warn!("flush on binder thread exit failed: {e}");
        }
        exit_thread(&self.driver, "");
    }
}

/// How many connections to a broker this thread lost, each with its calls; 0 on a driver.
fn connections_lost() -> u64 {
    #[cfg(feature = "broker")]
    return crate::broker_driver::connections_lost();
    #[cfg(not(feature = "broker"))]
    0
}

/// `BINDER_THREAD_EXIT`, a failure logged with `when`: the driver forgets this thread.
fn exit_thread(driver: &File, when: &str) {
    #[cfg(feature = "broker")]
    if let Some(broker) = crate::broker_driver::active() {
        return broker.thread_exit();
    }
    if let Err(e) = binder::thread_exit(driver, 0) {
        log::warn!("BINDER_THREAD_EXIT{when} failed: {e}");
    }
}

/// `BINDER_WRITE_READ`, made again when a signal interrupts it.
///
/// # Safety
///
/// As [`binder::write_read`]: `write` frees a buffer only through `free_buffer` (`sys` doc).
unsafe fn write_read_retrying(
    driver: &File,
    write: &[u8],
    read: &mut [u8],
    bwr: &mut binder::binder_write_read,
) -> rustix::io::Result<()> {
    #[cfg(feature = "broker")]
    if let Some(broker) = crate::broker_driver::active() {
        // SAFETY: the caller's contract, which the broker's side reads as the driver does.
        return unsafe { broker.write_read(write, read, bwr) };
    }
    loop {
        // SAFETY: the caller's contract, as above.
        match unsafe { binder::write_read(driver, write, read, bwr) } {
            Err(rustix::io::Errno::INTR) => {}
            res => return res,
        }
    }
}

/// Arms [`ThreadExitGuard`] once per thread, from `write_read_once` (every round trip).
fn ensure_thread_exit_guard(driver: &Arc<File>) {
    let _ = THREAD_EXIT_GUARD.try_with(|g| {
        g.get_or_init(|| ThreadExitGuard {
            driver: Arc::clone(driver),
        });
    });
}

// ---- RPC calling context: see module doc "RPC calling context" ----
#[cfg(feature = "rpc")]
thread_local! {
    static RPC_CALLING: std::cell::RefCell<Option<std::sync::Arc<crate::rpc::transport::PeerIdentity>>> =
        const { std::cell::RefCell::new(None) };
    /// Session caps beside `RPC_CALLING`, a `Cell` on purpose; see module doc (RPC context).
    static RPC_CALLING_CAPS: std::cell::Cell<Option<crate::TransportCaps>> =
        const { std::cell::Cell::new(None) };
}

/// Uid for uid-less peers: `(uid_t)-1` matches no uid ACL and is not root; Plan 2-16 §1.2.
#[cfg(feature = "rpc")]
pub(crate) const RPC_UNKNOWN_CALLING_UID: binder::uid_t = binder::uid_t::MAX;

/// Sets or clears both RPC calling cells for one scope, restoring both on drop (see module doc).
#[cfg(feature = "rpc")]
pub(crate) struct RpcCallingGuard {
    previous: Option<std::sync::Arc<crate::rpc::transport::PeerIdentity>>,
    previous_caps: Option<crate::TransportCaps>,
}

#[cfg(feature = "rpc")]
impl RpcCallingGuard {
    /// Installs the peer and the `caps` snapshotted at dispatch for one handler.
    pub(crate) fn install(
        peer: std::sync::Arc<crate::rpc::transport::PeerIdentity>,
        caps: crate::TransportCaps,
    ) -> Self {
        let previous = RPC_CALLING.with(|c| c.borrow_mut().replace(peer));
        let previous_caps = RPC_CALLING_CAPS.with(|c| c.replace(Some(caps)));
        RpcCallingGuard {
            previous,
            previous_caps,
        }
    }

    /// Clears the RPC context while the driver runs user code here; see module doc.
    pub(crate) fn suspend() -> Self {
        let previous = RPC_CALLING.with(|c| c.borrow_mut().take());
        let previous_caps = RPC_CALLING_CAPS.with(|c| c.take());
        RpcCallingGuard {
            previous,
            previous_caps,
        }
    }
}

#[cfg(feature = "rpc")]
impl Drop for RpcCallingGuard {
    fn drop(&mut self) {
        RPC_CALLING.with(|c| *c.borrow_mut() = self.previous.take());
        RPC_CALLING_CAPS.with(|c| c.set(self.previous_caps.take()));
    }
}

/// A local peer's kernel-vouched `(uid, pid)`, else `(RPC_UNKNOWN_CALLING_UID, -1)`.
#[cfg(feature = "rpc")]
pub(crate) fn peer_uid_pid(
    peer: &crate::rpc::transport::PeerIdentity,
) -> (binder::uid_t, binder::pid_t) {
    match peer {
        crate::rpc::transport::PeerIdentity::Local { uid, pid } => (*uid, *pid),
        _ => (RPC_UNKNOWN_CALLING_UID, -1),
    }
}

/// The RPC caller's `(uid, pid)` if dispatching RPC; never touches `THREAD_STATE`/`ProcessState`.
#[inline]
fn rpc_calling() -> Option<(binder::uid_t, binder::pid_t)> {
    #[cfg(feature = "rpc")]
    {
        RPC_CALLING.with(|c| c.borrow().as_deref().map(peer_uid_pid))
    }
    #[cfg(not(feature = "rpc"))]
    {
        None
    }
}

/// The caller of the in-flight binder transaction, tagged by transport so
/// handler-side authorization can branch **explicitly** — the kernel and
/// RPC trust boundaries are genuinely different and must not be papered
/// over (Plan 2-16). Returned by [`calling_caller`].
///
/// Authorization differs by arm:
/// - [`Caller::Kernel`] — Android permissions (`@EnforcePermission` /
///   [`crate::permission_controller::check_permission`]), `uid`/`pid`
///   ACLs, or the SELinux `sid`.
/// - `Caller::Rpc` (with the `rpc` feature) — the transport's own trust
///   boundary: a Unix `PeerIdentity::Local` uid ACL, a TLS
///   `Certificate` subject/fingerprint allowlist, etc.
///   `@EnforcePermission` is **denied** over RPC (Plan 2-16 Phase A).
///
/// What the transport can *do* is not part of this value: capabilities
/// belong to the dispatch (for RPC, to the session it arrived on), not to
/// the caller identity, and a `Caller` is `Clone` and outlives its
/// handler. Ask [`calling_caps`] inside the handler instead.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum Caller {
    /// A kernel-binder caller. `sid` is the SELinux context when the
    /// target binder requested it (`BinderFeatures::set_requesting_sid`,
    /// or the context manager on a SELinux host; see [`get_calling_sid`]).
    Kernel {
        /// Caller effective uid (kernel `sender_euid`).
        uid: binder::uid_t,
        /// Caller pid (kernel `sender_pid`).
        pid: binder::pid_t,
        /// SELinux context, if delivered (see [`get_calling_sid`]).
        sid: Option<CString>,
    },
    /// An RPC caller, identified by its transport peer identity.
    #[cfg(feature = "rpc")]
    Rpc(crate::rpc::transport::PeerIdentity),
    /// This process, calling one of its own local binders through a
    /// generated proxy while no transaction is in flight on the thread (a
    /// sync-only service reached through its async view, see
    /// [`Strong::into_async`](crate::Strong::into_async)). `uid` and `pid`
    /// are this process's own, as [`get_calling_uid`] and
    /// [`get_calling_pid`] report outside a transaction.
    ///
    /// `@EnforcePermission` decides such a call for this process, as AOSP
    /// Java checks a call made outside a transaction. Inside a kernel or RPC
    /// handler the same call reports that handler's caller instead.
    InProcess {
        /// This process's uid (`getuid(2)`).
        uid: binder::uid_t,
        /// This process's pid (`getpid(2)`).
        pid: binder::pid_t,
    },
}

/// The caller of the current in-flight binder transaction, tagged by
/// transport ([`Caller`]), or `None` when this thread is not dispatching
/// one. Pure-RPC safe (never forces the kernel `THREAD_STATE` /
/// `ProcessState`).
///
/// A local binder called in-process through a generated proxy with no
/// transaction in flight reports [`Caller::InProcess`] while its dispatch
/// runs; [`is_handling_transaction`](crate::is_handling_transaction) stays
/// `false` there.
///
/// `None` covers every thread that has no call to answer for: a thread or
/// task the handler started, and a method of a local service called
/// directly through its `Strong<dyn IFoo>`, which is a plain method call
/// with no dispatch. [`get_calling_uid`] answers this process's uid in both,
/// so a check that may run off the handler's thread should decide here,
/// where "no caller" is told from a caller.
///
/// This is the transport-aware basis for handler-side authorization: a
/// service `match`es on the [`Caller`] arm and applies the right check
/// (Android permission vs uid ACL vs TLS-cert allowlist). For a single
/// injectable policy across both transports, see
/// [`crate::permission_controller::PermissionAuthority`].
pub fn calling_caller() -> Option<Caller> {
    // RPC first: it never forces the ProcessState-coupled kernel thread-local.
    #[cfg(feature = "rpc")]
    {
        if let Some(peer) = RPC_CALLING.with(|c| c.borrow().as_deref().cloned()) {
            return Some(Caller::Rpc(peer));
        }
    }
    if !ProcessState::is_initialized() {
        return None;
    }
    let kernel = kernel_transaction(|tr| Caller::Kernel {
        uid: tr.calling_uid,
        pid: tr.calling_pid,
        sid: tr.calling_sid.clone(),
    });
    kernel.or_else(|| {
        IN_PROCESS_CALL.with(Cell::get).then(|| Caller::InProcess {
            uid: own_uid(),
            pid: own_pid(),
        })
    })
}

thread_local! {
    // Set by `LocalCallGuard` for an in-process call made outside any transaction.
    static IN_PROCESS_CALL: Cell<bool> = const { Cell::new(false) };
}

/// One in-process transact through a generated proxy (plan 17 K-4, D-11, D-12).
///
/// The service's `check_interface` installs the request header's strict-mode
/// policy and work source on the running thread; this restores the caller's
/// values when the dispatch returns or unwinds, so a reused pool thread does
/// not keep them. When no transaction is in flight it also opens the
/// in-process frame that [`calling_caller`] reports as [`Caller::InProcess`].
/// The saved values live in this guard on the caller's stack and no
/// `THREAD_STATE` borrow is held across the dispatch (R1, pattern P3).
pub(crate) struct LocalCallGuard {
    strict_mode_policy: i32,
    work_source: WorkSource,
    in_process_call: bool,
}

impl LocalCallGuard {
    pub(crate) fn enter() -> Self {
        let strict_mode_policy = get_strict_mode_policy();
        let work_source = work_source();
        let opens_frame = !is_handling_transaction();
        let in_process_call = IN_PROCESS_CALL.with(|c| c.replace(c.get() || opens_frame));
        LocalCallGuard {
            strict_mode_policy,
            work_source,
            in_process_call,
        }
    }
}

impl Drop for LocalCallGuard {
    fn drop(&mut self) {
        set_strict_mode_policy(self.strict_mode_policy);
        replace_work_source(self.work_source);
        IN_PROCESS_CALL.with(|c| c.set(self.in_process_call));
    }
}

/// A `BR_TRANSACTION`'s identity; drop restores the outer frame and policy (module doc, R1 P3).
struct TransactionFrame<'a> {
    thread_state: &'a RefCell<ThreadState>,
    transaction: Option<TransactionState>,
    strict_mode_policy: i32,
}

impl<'a> TransactionFrame<'a> {
    fn enter(thread_state: &'a RefCell<ThreadState>, current: TransactionState) -> Self {
        let mut state = thread_state.borrow_mut();
        let transaction = state.transaction.replace(current);
        let strict_mode_policy = state.strict_mode_policy;
        TransactionFrame {
            thread_state,
            transaction,
            strict_mode_policy,
        }
    }
}

impl Drop for TransactionFrame<'_> {
    fn drop(&mut self) {
        match self.thread_state.try_borrow_mut() {
            // Undo `check_interface`'s policy overwrite, as AOSP `executeCommand` does.
            Ok(mut state) => {
                state.transaction = self.transaction.take();
                state.strict_mode_policy = self.strict_mode_policy;
            }
            Err(_) => log::error!("BR_TRANSACTION: thread state borrowed; frame not restored"),
        }
    }
}

/// What the in-flight transaction arrived over, as a
/// [`TransportCaps`](crate::TransportCaps) set, or `None` when this
/// thread is not dispatching one.
///
/// This is the server-side counterpart of
/// [`Client::caps`](crate::Client::caps): a handler that wants to call
/// back into its caller — hand it a pipe, park a callback binder, start
/// a stream — can ask here whether that is possible before promising it.
///
/// Kernel binder is always the full set. An RPC caller's value is the
/// snapshot taken when the transaction was dispatched, so it does not
/// change under a running handler even if the session gains or loses a
/// connection meanwhile.
///
/// The **innermost** dispatch answers. Binder's nested IPC can deliver a
/// re-entrant kernel transaction to a thread that is running an RPC
/// handler (the handler made an outgoing kernel call); inside that kernel
/// handler this reports the full kernel set, not the suspended RPC
/// session's caps, and the RPC value comes back when it returns.
///
/// Pure-RPC safe: the RPC arm never touches the kernel thread-local or
/// [`ProcessState`].
pub fn calling_caps() -> Option<crate::TransportCaps> {
    // RPC first, as in `calling_caller`; `suspend` clears it so the innermost dispatch answers.
    #[cfg(feature = "rpc")]
    {
        if let Some(caps) = RPC_CALLING_CAPS.with(|c| c.get()) {
            return Some(caps);
        }
    }
    kernel_transaction(|_| crate::TransportCaps::of_driver())
}

// `return_to_str` special-cases BR_TRANSACTION_SEC_CTX (nr=2), so nr=20 is PENDING_FROZEN.
const RETURN_STRINGS: [&str; 23] = [
    "BR_ERROR",
    "BR_OK",
    "BR_TRANSACTION",
    "BR_REPLY",
    "BR_ACQUIRE_RESULT",
    "BR_DEAD_REPLY",
    "BR_TRANSACTION_COMPLETE",
    "BR_INCREFS",
    "BR_ACQUIRE",
    "BR_RELEASE",
    "BR_DECREFS",
    "BR_ATTEMPT_ACQUIRE",
    "BR_NOOP",
    "BR_SPAWN_LOOPER",
    "BR_FINISHED",
    "BR_DEAD_BINDER",
    "BR_CLEAR_DEATH_NOTIFICATION_DONE",
    "BR_FAILED_REPLY",
    "BR_FROZEN_REPLY",
    "BR_ONEWAY_SPAM_SUSPECT",
    "BR_TRANSACTION_PENDING_FROZEN",
    "BR_FROZEN_BINDER",
    "BR_CLEAR_FREEZE_NOTIFICATION_DONE",
];

fn return_to_str(cmd: std::os::raw::c_uint) -> &'static str {
    if cmd == binder::BR_TRANSACTION_SEC_CTX {
        "BR_TRANSACTION_SEC_CTX"
    } else {
        let idx: usize = (cmd & binder::_IOC_NRMASK) as _;

        if idx < RETURN_STRINGS.len() {
            RETURN_STRINGS[idx]
        } else {
            "Unknown BR_ return"
        }
    }
}

// Indexed by _IOC_NR; also names refused freeze commands.
const COMMAND_STRINGS: [&str; 22] = [
    "BC_TRANSACTION",
    "BC_REPLY",
    "BC_ACQUIRE_RESULT",
    "BC_FREE_BUFFER",
    "BC_INCREFS",
    "BC_ACQUIRE",
    "BC_RELEASE",
    "BC_DECREFS",
    "BC_INCREFS_DONE",
    "BC_ACQUIRE_DONE",
    "BC_ATTEMPT_ACQUIRE",
    "BC_REGISTER_LOOPER",
    "BC_ENTER_LOOPER",
    "BC_EXIT_LOOPER",
    "BC_REQUEST_DEATH_NOTIFICATION",
    "BC_CLEAR_DEATH_NOTIFICATION",
    "BC_DEAD_BINDER_DONE",
    "BC_TRANSACTION_SG",
    "BC_REPLY_SG",
    "BC_REQUEST_FREEZE_NOTIFICATION",
    "BC_CLEAR_FREEZE_NOTIFICATION",
    "BC_FREEZE_NOTIFICATION_DONE",
];

fn command_to_str(cmd: std::os::raw::c_uint) -> &'static str {
    let idx: usize = (cmd & 0xFF) as _;

    if idx < COMMAND_STRINGS.len() {
        COMMAND_STRINGS[idx]
    } else {
        "Unknown BC_ command"
    }
}

const WORK_SOURCE_PROPAGATED_BIT_INDEX: i64 = 32;
pub(crate) const UNSET_WORK_SOURCE: i32 = -1;

#[derive(Debug, Clone)]
struct TransactionState {
    calling_pid: binder::pid_t,
    /// Copied on receipt: a handler may free the transaction buffer before it reads the sid.
    calling_sid: Option<CString>,
    calling_uid: binder::uid_t,
    last_transaction_binder_flags: u32,
    /// AOSP `mHasExplicitIdentity`: set by `clear_calling_identity`, reset per `BR_TRANSACTION`.
    has_explicit_identity: bool,
}

impl TransactionState {
    fn from_transaction_data(data: &TransactionData, calling_sid: Option<CString>) -> Self {
        TransactionState {
            calling_pid: data.sender_pid,
            calling_sid,
            calling_uid: data.sender_euid,
            last_transaction_binder_flags: data.flags,
            has_explicit_identity: false,
        }
    }
}

/// The calling sid of a `BR_TRANSACTION_SEC_CTX` whose `secctx` is this; see [`get_calling_sid`].
fn calling_sid_at(secctx: binder::binder_uintptr_t) -> Option<CString> {
    let addr = usize::try_from(secctx).ok().filter(|&addr| addr != 0)?;
    sid_at(
        addr,
        selinux_available(),
        ProcessState::as_self().mapped_range(),
    )
}

/// Only SELinux counts the NUL in `len`: process_state.rs "Context manager security context".
fn sid_at(addr: usize, selinux: bool, mapped: std::ops::Range<usize>) -> Option<CString> {
    if !selinux {
        return None;
    }
    if !mapped.contains(&addr) {
        log::error!("BR_TRANSACTION_SEC_CTX: secctx {addr:#x} is outside the receive mapping");
        return None;
    }
    copy_c_string(addr, mapped.end)
}

/// `addr` up to a NUL before `end`, copied by the kernel: an unreadable page is `None`, no fault.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn copy_c_string(addr: usize, end: usize) -> Option<CString> {
    let page = rustix::param::page_size();
    let pid = rustix::process::getpid().as_raw_nonzero().get();
    let mut bytes: Vec<u8> = Vec::new();
    let mut at = addr;
    while at < end {
        let want = (page - at % page).min(end - at);
        let filled = bytes.len();
        bytes.resize(filled + want, 0);
        let local = libc::iovec {
            iov_base: bytes[filled..].as_mut_ptr().cast(),
            iov_len: want,
        };
        let remote = libc::iovec {
            iov_base: at as *mut libc::c_void,
            iov_len: want,
        };
        // SAFETY: `local` is the `want` bytes just appended; only the kernel reads `remote`.
        let got = unsafe { libc::process_vm_readv(pid, &local, 1, &remote, 1, 0) };
        let got = usize::try_from(got).ok().filter(|&got| got <= want)?;
        bytes.truncate(filled + got);
        if let Some(nul) = bytes[filled..].iter().position(|&byte| byte == 0) {
            bytes.truncate(filled + nul);
            return CString::new(bytes).ok();
        }
        if got < want {
            return None;
        }
        at += want;
    }
    None
}

/// No kernel binder here, so no `BR_TRANSACTION_SEC_CTX` reaches this.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn copy_c_string(_addr: usize, _end: usize) -> Option<CString> {
    None
}

/// AOSP `packCallingIdentity` layout; see module doc "Calling-identity token".
fn pack_calling_identity(has_explicit: bool, uid: binder::uid_t, pid: binder::pid_t) -> i64 {
    let pid_low = pid as u32;
    let pid_low = if has_explicit {
        pid_low | (1 << 30)
    } else {
        pid_low & !(1 << 30)
    };
    let token = ((uid as u64) << 32) | (pid_low as u64);
    token as i64
}

fn unpack_has_explicit_identity(token: i64) -> bool {
    ((token as i32) & (1 << 30)) != 0
}

fn unpack_calling_uid(token: i64) -> binder::uid_t {
    (token >> 32) as binder::uid_t
}

fn unpack_calling_pid(token: i64) -> binder::pid_t {
    let encoded = token as i32;
    if (encoded & (1 << 31)) != 0 {
        // Negative PID — restore the sign bit overlap with bit 30.
        (encoded | (1 << 30)) as binder::pid_t
    } else {
        (encoded & !(1 << 30)) as binder::pid_t
    }
}

// Inbound BR_RELEASE/BR_DECREFS ids (not pointers) of our natives; `process_pending_derefs`.
struct BinderDerefs {
    pending_strong_derefs: VecDeque<u64>,
    pending_weak_derefs: VecDeque<u64>,
}

impl BinderDerefs {
    fn new() -> Self {
        BinderDerefs {
            pending_strong_derefs: VecDeque::new(),
            pending_weak_derefs: VecDeque::new(),
        }
    }
}

/// Drains `BR_RELEASE`/`BR_DECREFS` ids; see module doc "R1 at specific call sites".
fn process_pending_derefs() -> Result<()> {
    loop {
        // Drain weak fully; re-take per batch, since a user `Inner<T>::drop` may queue more.
        loop {
            let batch: VecDeque<u64> =
                BINDER_DEREFS.with(|d| std::mem::take(&mut d.borrow_mut().pending_weak_derefs));
            if batch.is_empty() {
                break;
            }
            for id in batch {
                if ProcessState::as_self().deref_native_kernel(id).is_none() {
                    log::trace!("BR_DECREFS for unknown native id {id}");
                }
            }
        }

        // Pop one strong id, dispatch outside the borrow; none left means both queues are empty.
        let id = BINDER_DEREFS.with(|d| d.borrow_mut().pending_strong_derefs.pop_front());
        match id {
            Some(id) => {
                if ProcessState::as_self().deref_native_kernel(id).is_none() {
                    log::trace!("BR_RELEASE for unknown native id {id}");
                }
            }
            None => return Ok(()),
        }
    }
}

pub(crate) struct ThreadState {
    in_parcel: CommandStream,
    out_parcel: CommandStream,
    transaction: Option<TransactionState>,
    strict_mode_policy: i32,
    is_looper: bool,
    is_flushing: bool,
    /// Bumped per driver consume of `out_parcel`: "still queued" vs "consumed and refilled".
    out_flush_epoch: u64,
    call_restriction: CallRestriction,
    driver: Arc<File>,
}

impl ThreadState {
    fn new() -> Self {
        ThreadState {
            in_parcel: CommandStream::new(),
            out_parcel: CommandStream::new(),
            transaction: None,
            strict_mode_policy: 0,
            is_looper: false,
            is_flushing: false,
            out_flush_epoch: 0,
            call_restriction: ProcessState::as_self().call_restriction(),
            driver: ProcessState::as_self().driver(),
        }
    }

    pub(crate) fn set_strict_mode_policy(&mut self, policy: i32) {
        self.strict_mode_policy = policy;
    }

    /// Next command's `(flush epoch, out_parcel length)`, for [`rewind_to`](Self::rewind_to).
    fn unflushed_mark(&self) -> (u64, usize) {
        (self.out_flush_epoch, self.out_parcel.data_size())
    }

    /// Drops the bytes queued since `mark`: their length, or `None` if none or they went out.
    fn rewind_to(&mut self, mark: (u64, usize)) -> Option<usize> {
        let (epoch, len) = mark;
        let queued = self.out_parcel.data_size();
        if self.out_flush_epoch != epoch || queued <= len {
            return None;
        }
        let _ = self.out_parcel.set_data_size(len);
        Some(queued - len)
    }

    pub(crate) fn _strict_mode_policy(&self) -> i32 {
        self.strict_mode_policy
    }

    pub(crate) fn last_transaction_binder_flags(&self) -> u32 {
        match &self.transaction {
            Some(tr) => tr.last_transaction_binder_flags,
            None => 0,
        }
    }

    fn is_process_pending_derefs(&mut self) -> bool {
        self.in_parcel.data_position() >= self.in_parcel.data_size()
    }

    fn write_transaction_data(
        &mut self,
        cmd: u32,
        mut flags: u32,
        handle: u32,
        code: u32,
        data: &Parcel,
        status: &i32,
    ) -> Result<()> {
        log::trace!(
            "write_transaction_data: {} {flags:X} {handle} {code}\n{:?}",
            command_to_str(cmd),
            data
        );
        let mut tr = TransactionData::default();
        tr.set_target_handle(handle);
        tr.code = code;
        if *status == StatusCode::Ok.into() {
            tr.data_size = data.ipc_data_size() as _;
            tr.offsets_size = (data.objects.len() * std::mem::size_of::<binder_size_t>()) as _;
            tr.buffer = data.as_ptr() as _;
            tr.offsets = data.objects.as_ptr() as _;
        } else {
            flags |= binder::TF_STATUS_CODE;
            tr.data_size = std::mem::size_of::<i32>() as _;
            tr.buffer = status as *const i32 as _;
        }
        tr.flags = flags;

        let start = self.out_parcel.data_size();
        self.out_parcel.write_cmd::<u32>(&cmd)?;
        if let Err(e) = self.out_parcel.write_transaction(&tr) {
            // Roll back the orphan cmd word: a bare BC_* opcode would desync the driver.
            let _ = self.out_parcel.set_data_size(start);
            return Err(e);
        }

        Ok(())
    }
}

pub(crate) fn set_call_restriction(call_restriction: CallRestriction) {
    THREAD_STATE.with(|thread_state| {
        thread_state.borrow_mut().call_restriction = call_restriction;
    })
}

pub(crate) fn call_restriction() -> CallRestriction {
    THREAD_STATE.with(|thread_state| thread_state.borrow().call_restriction)
}

/// Set the per-thread strict-mode policy bits to attach to the next
/// outgoing transaction header.
///
/// The next `Parcel::write_interface_token` (and AIDL-generated client
/// stubs that call it) prepends the policy as a 32-bit prefix before the
/// interface header, matching AOSP `Parcel::writeInterfaceToken`
/// (`frameworks/native/libs/binder/Parcel.cpp`). The server-side
/// `check_interface` extracts the prefix back into the receiving thread's
/// state, where it is read by the framework `StrictMode` enforcement
/// code.
///
/// `policy == 0` (default) keeps the wire byte-identical to legacy
/// behavior. Non-zero values are framework-defined bit flags — opt in
/// only when interoperating with Android system_server's strict-mode
/// chain (disk-I/O / network-on-main-thread / etc. policies).
///
/// No-op in a process where kernel binder is not initialized (pure-RPC
/// process).
///
/// Mirrors AOSP `IPCThreadState::setStrictModePolicy(int32_t)`
/// (`IPCThreadState.cpp:575`).
pub fn set_strict_mode_policy(policy: i32) {
    // Pure-RPC process: `ThreadState::new` would panic pulling `ProcessState`.
    if !ProcessState::is_initialized() {
        return;
    }
    THREAD_STATE.with(|thread_state| {
        thread_state.borrow_mut().set_strict_mode_policy(policy);
    })
}

/// Read the per-thread strict-mode policy bits.
///
/// On a server thread that has just received a `BR_TRANSACTION`, returns
/// the policy that was attached to the inbound header by the caller's
/// `Parcel::write_interface_token` (extracted in `check_interface`).
/// On a client thread, returns whatever was last set by
/// [`set_strict_mode_policy`] (default `0`).
///
/// Returns `0` in a process where kernel binder is not initialized
/// (pure-RPC process).
///
/// Mirrors AOSP `IPCThreadState::getStrictModePolicy() const`
/// (`IPCThreadState.cpp:580`).
pub fn get_strict_mode_policy() -> i32 {
    if !ProcessState::is_initialized() {
        return 0;
    }
    THREAD_STATE.with(|thread_state| thread_state.borrow().strict_mode_policy)
}

/// AOSP `IPCThreadState::mWorkSource` + `mPropagateWorkSource`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WorkSource {
    uid: binder::uid_t,
    propagate: bool,
}

impl WorkSource {
    const UNSET: WorkSource = WorkSource {
        uid: UNSET_WORK_SOURCE as binder::uid_t,
        propagate: false,
    };

    // Zero-extended, unlike AOSP, so an unset uid keeps the propagate bit on restore.
    fn token(self) -> i64 {
        ((self.propagate as i64) << WORK_SOURCE_PROPAGATED_BIT_INDEX) | (self.uid as i64)
    }

    fn from_token(token: i64) -> Self {
        WorkSource {
            uid: token as u32 as binder::uid_t,
            propagate: (token >> WORK_SOURCE_PROPAGATED_BIT_INDEX) & 1 == 1,
        }
    }
}

thread_local! {
    // Not a `ThreadState` field: it must work without `ProcessState` (pure-RPC, idle clients).
    static WORK_SOURCE: Cell<WorkSource> = const { Cell::new(WorkSource::UNSET) };
}

fn work_source() -> WorkSource {
    WORK_SOURCE.with(Cell::get)
}

fn replace_work_source(ws: WorkSource) -> WorkSource {
    WORK_SOURCE.with(|c| c.replace(ws))
}

/// Unset work source for one inbound dispatch (AOSP `BR_TRANSACTION`); restored on drop.
pub(crate) struct WorkSourceDispatchGuard {
    saved: WorkSource,
}

impl WorkSourceDispatchGuard {
    pub(crate) fn enter() -> Self {
        WorkSourceDispatchGuard {
            saved: replace_work_source(WorkSource::UNSET),
        }
    }
}

impl Drop for WorkSourceDispatchGuard {
    fn drop(&mut self) {
        let _ = WORK_SOURCE.try_with(|c| c.set(self.saved));
    }
}

/// Set the uid of the work being done on behalf of the current caller and
/// mark it for propagation, so every outgoing kernel binder call made from
/// this thread carries it in the request header until it is cleared or
/// restored. Returns a token for [`restore_calling_work_source`].
///
/// The work source is per-thread state that exists outside transactions:
/// a client thread sets it before calling, and a server reads what the
/// caller sent with [`get_calling_work_source_uid`]. A value received in a
/// transaction is **not** propagated further unless the handler sets it
/// again. An inbound dispatch starts from the unset value and the thread's
/// previous value comes back when the handler returns.
///
/// Mirrors AOSP `IPCThreadState::setCallingWorkSourceUid`
/// (`IPCThreadState.cpp:589`) and Java `Binder.setCallingWorkSourceUid`.
///
/// # Transports
///
/// Only the kernel binder request header has a work-source field; the RPC
/// wire format (AOSP's included) has none. Inside an RPC handler,
/// [`get_calling_work_source_uid`] therefore reports the unset value, and a
/// value set there propagates only to kernel binder calls the handler
/// makes. Pure-RPC processes can call these functions freely.
pub fn set_calling_work_source_uid(uid: binder::uid_t) -> i64 {
    replace_work_source(WorkSource {
        uid,
        propagate: true,
    })
    .token()
}

/// Keeps the propagation flag; `check_interface` installs the header's value (AOSP internal).
pub(crate) fn set_calling_work_source_uid_without_propagation(uid: binder::uid_t) -> i64 {
    let current = work_source();
    replace_work_source(WorkSource { uid, ..current }).token()
}

/// The work source uid of the current thread: inside a kernel binder
/// handler, the value the caller sent (`u32::MAX` when it sent none);
/// elsewhere, whatever this thread last set. The unset value is AOSP
/// `kUnsetWorkSource` (`-1`) viewed as `uid_t`.
///
/// Mirrors AOSP `IPCThreadState::getCallingWorkSourceUid`
/// (`IPCThreadState.cpp:614`). See [`set_calling_work_source_uid`] for the
/// propagation rules and the RPC behavior.
pub fn get_calling_work_source_uid() -> binder::uid_t {
    work_source().uid
}

/// Set the work source to unset **and mark it for propagation**, so
/// outgoing kernel calls send the unset value rather than one inherited
/// from an earlier [`set_calling_work_source_uid`]. Returns a token for
/// [`restore_calling_work_source`].
///
/// Mirrors AOSP `IPCThreadState::clearCallingWorkSource`
/// (`IPCThreadState.cpp:619`), which is `setCallingWorkSourceUid(-1)`.
pub fn clear_calling_work_source() -> i64 {
    set_calling_work_source_uid(UNSET_WORK_SOURCE as binder::uid_t)
}

/// Restore the work source uid and propagation flag saved in a token from
/// [`set_calling_work_source_uid`] or [`clear_calling_work_source`].
///
/// Mirrors AOSP `IPCThreadState::restoreCallingWorkSource`
/// (`IPCThreadState.cpp:624`). The token is only meaningful to this
/// function; its bit layout is not a stable interface.
pub fn restore_calling_work_source(token: i64) {
    replace_work_source(WorkSource::from_token(token));
}

/// Stop propagating the work source on outgoing calls; the uid itself is
/// kept. Mirrors AOSP `IPCThreadState::clearPropagateWorkSource`
/// (`IPCThreadState.cpp:604`).
pub fn clear_propagate_work_source() {
    let current = work_source();
    replace_work_source(WorkSource {
        propagate: false,
        ..current
    });
}

/// Whether outgoing kernel binder calls from this thread carry the work
/// source uid (otherwise they send the unset value). Mirrors AOSP
/// `IPCThreadState::shouldPropagateWorkSource` (`IPCThreadState.cpp:609`).
pub fn should_propagate_work_source() -> bool {
    work_source().propagate
}

pub(crate) fn _setup_polling() -> Result<()> {
    THREAD_STATE.with(|thread_state| -> Result<()> {
        thread_state
            .borrow_mut()
            .out_parcel
            .write_cmd::<u32>(&binder::BC_ENTER_LOOPER)
    })?;
    flush_commands()?;
    Ok(())
}

enum UntilResponse {
    Reply,
    TransactionComplete,
}

fn wait_for_response(until: UntilResponse) -> Result<Option<Parcel>> {
    THREAD_STATE.with(|thread_state| -> Result<Option<Parcel>> {
        let lost = connections_lost();
        loop {
            // On a broker: what is waited for went with the connection it was sent on.
            if connections_lost() != lost {
                return Err(StatusCode::DeadObject);
            }
            read_from_driver()?;

            if thread_state.borrow().in_parcel.is_empty() {
                continue;
            }
            let cmd: u32 = thread_state.borrow_mut().in_parcel.read_cmd::<i32>()? as _;

            log::trace!("{:?}", return_to_str(cmd));

            match cmd {
                binder::BR_ONEWAY_SPAM_SUSPECT => {
                    log::error!("Process seems to be sending too many oneway calls.");
                    log::error!("{}", Backtrace::capture());

                    if let UntilResponse::TransactionComplete = until {
                        break;
                    }
                }
                binder::BR_TRANSACTION_COMPLETE => {
                    if let UntilResponse::TransactionComplete = until {
                        break;
                    }
                }
                binder::BR_TRANSACTION_PENDING_FROZEN => {
                    log::warn!("Sending oneway calls to frozen process.");
                    break;
                }
                binder::BR_DEAD_REPLY => {
                    return Err(StatusCode::DeadObject);
                }
                binder::BR_FAILED_REPLY | binder::BR_FROZEN_REPLY => {
                    log::error!(
                        "Received {} transaction reply for pid {}",
                        return_to_str(cmd as _),
                        thread_state
                            .borrow()
                            .transaction
                            .as_ref()
                            .map_or(0, |state| state.calling_pid)
                    );
                    return Err(StatusCode::FailedTransaction);
                }
                binder::BR_ACQUIRE_RESULT => {
                    // Answers `BC_ATTEMPT_ACQUIRE`, which this crate never sends.
                    thread_state.borrow_mut().in_parcel.read_cmd::<i32>()?;
                    if cfg!(debug_assertions) {
                        panic!("Unexpected BR_ACQUIRE_RESULT");
                    }
                }
                binder::BR_REPLY => {
                    let tr = thread_state.borrow_mut().in_parcel.read_transaction()?;
                    if let UntilResponse::Reply = until {
                        if (tr.flags & TF_STATUS_CODE) == 0 {
                            // SAFETY: the BR_REPLY just read, its buffer unshared until freed.
                            let reply = unsafe { driver_parcel(&tr) };
                            return Ok(Some(reply));
                        } else {
                            // SAFETY: guarded by the size check; buffer live until `free_buffer`.
                            let status: StatusCode =
                                if tr.data_size >= std::mem::size_of::<i32>() as u64 {
                                    unsafe { (*(tr.buffer as *const i32)).into() }
                                } else {
                                    log::error!(
                                        "Buffer too small for status code: {} < {}",
                                        tr.data_size,
                                        std::mem::size_of::<i32>()
                                    );
                                    StatusCode::BadValue
                                };
                            log::trace!("binder::BR_REPLY ({status})");
                            free_driver_buffer(&tr)?;

                            if status != StatusCode::Ok {
                                log::warn!("binder::BR_REPLY ({status})");
                                return Err(status);
                            }
                            // Status 0 returns too, as AOSP: module doc "Dispatch notes".
                            return Ok(Some(Parcel::new()));
                        }
                    } else {
                        free_driver_buffer(&tr)?;
                    }
                }
                _ => {
                    execute_command(cmd as _)?;
                }
            };
        }
        Ok(None)
    })
}

/// `BR_DEAD_BINDER` phases; a `queue_done` error or an obituary panic skips `flush` (module doc).
fn drive_dead_binder_handshake<O, Q, F>(
    handle: binder::binder_uintptr_t,
    obituary: O,
    queue_done: Q,
    flush: F,
) -> Result<()>
where
    O: FnOnce() -> Result<()>,
    Q: FnOnce() -> Result<()>,
    F: FnOnce() -> Result<()>,
{
    // Phase 1: dispatch recipients; never short-circuit, the handshake must complete.
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(obituary));
    let panicked = caught.is_err();
    let obituary_result = caught.unwrap_or_else(|payload| {
        let msg = crate::error::panic_message(&payload);
        error!("BR_DEAD_BINDER: obituary for handle {handle:X} panicked: {msg}");
        Err(StatusCode::Unknown)
    });

    // Phase 2: a failure skips phase 3 (see fn doc); log the obituary error it would hide.
    if let Err(qe) = queue_done() {
        if let Err(oe) = &obituary_result {
            error!(
                "BR_DEAD_BINDER: queue BC_DEAD_BINDER_DONE failed ({qe:?}) \
                 swallowing obituary error {oe:?} for handle {handle:X}"
            );
        }
        return Err(qe);
    }
    // The panic may have come from `talk_with_driver`: no re-entry; the next round trip sends it.
    if panicked {
        return obituary_result;
    }

    // Phase 3: always flush; log its error now, as the obituary error wins below.
    let flush_result = flush();
    if let Err(e) = &flush_result {
        error!(
            "finish_obituary failed for handle {handle:X}: {e:?}; \
             obituary_result: {obituary_result:?}"
        );
    }

    // The user-visible obituary error wins; the flush error surfaces only on its own.
    obituary_result?;
    flush_result?;
    Ok(())
}

/// `BR_FROZEN_BINDER`: queues the done once after `notify`, even if it panics.
fn drive_frozen_binder_handshake<N, Q>(
    cookie: binder::binder_uintptr_t,
    notify: N,
    queue_done: Q,
) -> Result<()>
where
    N: FnOnce(),
    Q: FnOnce() -> Result<()>,
{
    // User callbacks are caught one by one; this guards rsbinder's own code around them.
    if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(notify)) {
        let msg = crate::error::panic_message(&payload);
        error!("BR_FROZEN_BINDER: notification for cookie {cookie:X} panicked: {msg}");
    }
    queue_done()
}

/// `run_handler` over `transact` between observer calls, no borrow held (R1); `DeadObject` mapped.
fn dispatch_kernel_observed(
    binder: &SIBinder,
    transactable: &dyn Transactable,
    tr: &TransactionData,
    reader: &mut Parcel,
    reply: &mut Parcel,
) -> Result<()> {
    let code = tr.code;
    crate::observe::observed(
        // `descriptor()` is user code too, so it is looked up inside the caught closure.
        || crate::observe::TxnContext {
            descriptor: binder.descriptor(),
            code,
            method: transactable.transaction_name(code),
            is_oneway: tr.flags & TF_ONE_WAY != 0,
            calling_uid: tr.sender_euid,
            calling_pid: tr.sender_pid,
            transport: crate::TransportCaps::KERNEL,
        },
        || {
            run_handler(code, reply, |reply| {
                transactable.transact(code, reader, reply)
            })
        },
    )
    .map_err(handler_reply_status)
}

/// The native with `publish_native` id `target_ptr`, for 0 the context manager; else `DeadObject`.
fn transaction_target(target_ptr: binder_uintptr_t) -> Result<SIBinder> {
    if target_ptr != 0 {
        let id = target_ptr;
        return match ProcessState::as_self().lookup_native(id) {
            Some(arc) => Ok(SIBinder::from_arc(arc)),
            None => {
                log::error!("BR_TRANSACTION for unknown native id {id}");
                Err(StatusCode::DeadObject)
            }
        };
    }
    ProcessState::as_self().context_manager().ok_or_else(|| {
        log::error!("BR_TRANSACTION to handle 0 but no context manager set");
        StatusCode::DeadObject
    })
}

/// `BR_INCREFS`/`BR_ACQUIRE` (`cmd`): the native's count, then `done` with id and cookie.
fn acknowledge_ref(thread_state: &RefCell<ThreadState>, cmd: u32, done: u32) -> Result<()> {
    let (id, cookie_echo) = {
        let mut state = thread_state.borrow_mut();
        let id = state.in_parcel.read_cmd::<binder::binder_uintptr_t>()?;
        // The cookie (0 for our natives) is echoed verbatim in the done.
        (id, state.in_parcel.read_cmd::<binder::binder_uintptr_t>()?)
    };
    // Id bookkeeping only; the table entry keeps the native alive.
    if ProcessState::as_self().ref_native_kernel(id).is_none() {
        let name = return_to_str(cmd);
        log::error!("{name} for unknown native id {id}");
        debug_assert!(false, "{name} for unknown native id {id}");
    }
    let mut state = thread_state.borrow_mut();
    state.out_parcel.write_cmd::<u32>(&done)?;
    state
        .out_parcel
        .write_cmd::<binder::binder_uintptr_t>(&id)?;
    state
        .out_parcel
        .write_cmd::<binder::binder_uintptr_t>(&cookie_echo)
}

/// `BR_RELEASE` (`strong`) or `BR_DECREFS`: queued for `process_pending_derefs`, as AOSP.
fn defer_deref(thread_state: &RefCell<ThreadState>, strong: bool) -> Result<()> {
    let id = {
        let mut state = thread_state.borrow_mut();
        let id = state.in_parcel.read_cmd::<binder::binder_uintptr_t>()?;
        // The cookie echo is unused on the deferred-deref path.
        state.in_parcel.read_cmd::<binder::binder_uintptr_t>()?;
        id
    };
    BINDER_DEREFS.with(|binder_derefs| {
        let mut binder_derefs = binder_derefs.borrow_mut();
        if strong {
            binder_derefs.pending_strong_derefs.push_back(id);
        } else {
            binder_derefs.pending_weak_derefs.push_back(id);
        }
    });
    Ok(())
}

fn execute_command(cmd: i32) -> Result<()> {
    let cmd: std::os::raw::c_uint = cmd as _;

    THREAD_STATE.with(|thread_state| -> Result<()> {
        match cmd {
            binder::BR_ERROR => {
                let other: StatusCode = thread_state
                    .borrow_mut()
                    .in_parcel
                    .read_cmd::<i32>()?
                    .into();
                log::error!("binder::BR_ERROR ({other})");
                return Err(other);
            }
            binder::BR_OK => {}

            binder::BR_TRANSACTION_SEC_CTX | binder::BR_TRANSACTION => {
                let tr_secctx = {
                    let mut thread_state = thread_state.borrow_mut();
                    if cmd == binder::BR_TRANSACTION_SEC_CTX {
                        thread_state.in_parcel.read_transaction_secctx()?
                    } else {
                        TransactionDataSecctx {
                            transaction_data: thread_state.in_parcel.read_transaction()?,
                            secctx: 0,
                        }
                    }
                };

                let tr = &tr_secctx.transaction_data;
                // SAFETY: the BR_TRANSACTION just read; its buffer is unshared until freed.
                let mut reader = unsafe { driver_parcel(tr) };

                // TODO: AOSP `mServingStackPointer` is not tracked.

                // Built first: a panic in `calling_sid_at` then leaves the outer frame in place.
                let current = TransactionState::from_transaction_data(
                    &tr_secctx.transaction_data,
                    calling_sid_at(tr_secctx.secctx),
                );
                // After `reader`: an unwind restores the frame before it frees the buffer.
                let frame = TransactionFrame::enter(thread_state, current);
                // Unset until an AIDL stub's `check_interface` installs the caller's value.
                let _work_source = WorkSourceDispatchGuard::enter();

                // Nested IPC may enter from an RPC handler: suspend its calling context meanwhile.
                #[cfg(feature = "rpc")]
                let _rpc_suspended = RpcCallingGuard::suspend();

                // A oneway reply is never sent: no buffer unless the handler writes into it.
                let mut reply = if tr_secctx.transaction_data.flags & TF_ONE_WAY != 0 {
                    Parcel::with_capacity(0)
                } else {
                    Parcel::new()
                };

                let result = transaction_target(tr.target_ptr()).and_then(|target| {
                    // May be `None` for a user `IBinder`: reject, no panic.
                    match target.as_transactable() {
                        Some(t) => dispatch_kernel_observed(
                            &target,
                            t,
                            &tr_secctx.transaction_data,
                            &mut reader,
                            &mut reply,
                        ),
                        None => {
                            let id = tr.target_ptr();
                            log::error!(
                                "the target of BR_TRANSACTION (id {id}) is not Transactable"
                            );
                            Err(StatusCode::UnknownTransaction)
                        }
                    }
                });
                // Freed before the reply, as AOSP `executeCommand` does (b/238777741).
                drop(reader);
                let flags = tr_secctx.transaction_data.flags;
                // Outside the catch so the panic arm can rewind; see module doc "Dispatch notes".
                let queued_at = thread_state.borrow().unflushed_mark();
                let reply_result =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<()> {
                        if (flags & TF_ONE_WAY) == 0 {
                            let flags = flags & TF_CLEAR_BUF;
                            let status: i32 = match result {
                                Ok(_) => StatusCode::Ok.into(),
                                Err(err) => err.into(),
                            };
                            // BC_REPLY points at `reply`/`status`: a failed flush must rewind it.
                            thread_state.borrow_mut().write_transaction_data(
                                binder::BC_REPLY,
                                flags,
                                u32::MAX,
                                0,
                                &reply,
                                &status,
                            )?;
                            if let Err(e) = wait_for_response(UntilResponse::TransactionComplete) {
                                discard_unflushed_commands(thread_state, queued_at, true);
                                return Err(e);
                            }
                        } else if let Err(err) = result {
                            let mut log = format!(
                                "oneway function results for code {} on binder at {:X}",
                                tr_secctx.transaction_data.code,
                                tr_secctx.transaction_data.target_ptr()
                            );
                            log += &format!(" will be dropped but finished with status {err}");

                            if reply.data_size() != 0 {
                                log += &format!(" and reply parcel size {}", reply.data_size());
                            }
                            log::error!("{log}");
                        }
                        Ok(())
                    }));

                // Restored after the reply went out, as AOSP restores after `sendReply`.
                drop(frame);

                // Logged, not returned, as AOSP `sendReply`; module doc "Driver errors".
                match reply_result {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => log::error!(
                        "error in reply for code {}: {e}",
                        tr_secctx.transaction_data.code
                    ),
                    Err(payload) => {
                        // Rewind only this reply's bytes, no retry (module doc "Dispatch notes").
                        discard_unflushed_commands(thread_state, queued_at, false);
                        log::error!(
                            "reply path panicked for code {}; reply dropped: {}",
                            tr_secctx.transaction_data.code,
                            crate::error::panic_message(&payload)
                        );
                    }
                }
            }

            binder::BR_INCREFS => acknowledge_ref(thread_state, cmd, binder::BC_INCREFS_DONE)?,
            binder::BR_ACQUIRE => acknowledge_ref(thread_state, cmd, binder::BC_ACQUIRE_DONE)?,
            binder::BR_RELEASE => defer_deref(thread_state, true)?,
            binder::BR_DECREFS => defer_deref(thread_state, false)?,
            binder::BR_ATTEMPT_ACQUIRE => {
                let mut state = thread_state.borrow_mut();
                let id = state.in_parcel.read_cmd::<binder::binder_uintptr_t>()?;
                let _cookie_echo = state.in_parcel.read_cmd::<binder::binder_uintptr_t>()?;
                drop(state);

                // Alive entry ⟹ promote; an unknown id may race unpublish, so no debug_assert.
                let success = ProcessState::as_self().ref_native_kernel(id).is_some();

                let mut state = thread_state.borrow_mut();
                state
                    .out_parcel
                    .write_cmd::<u32>(&binder::BC_ACQUIRE_RESULT)?;
                state.out_parcel.write_cmd::<i32>(&(success as _))?;
            }
            binder::BR_NOOP => {}
            binder::BR_SPAWN_LOOPER => {
                // Logged there; the kernel never asks again (`requested_threads`), as in AOSP.
                let _ = ProcessState::as_self().spawn_pooled_thread(false);
            }
            binder::BR_FINISHED => {
                return Err(StatusCode::TimedOut);
            }
            binder::BR_DEAD_BINDER => {
                let handle = {
                    let mut state = thread_state.borrow_mut();
                    state.in_parcel.read_cmd::<binder::binder_uintptr_t>()?
                };

                log::trace!("BR_DEAD_BINDER: handle {handle:X}");

                // `binder_died` is not an RPC dispatch; hide the suspended RPC peer from it.
                #[cfg(feature = "rpc")]
                let _rpc_suspended = RpcCallingGuard::suspend();

                // Logged, not returned, as AOSP; module doc "Driver errors".
                if let Err(e) = drive_dead_binder_handshake(
                    handle,
                    || ProcessState::as_self().send_obituary_for_handle(handle as _),
                    || {
                        let mut state = thread_state.borrow_mut();
                        state
                            .out_parcel
                            .write_cmd::<u32>(&(binder::BC_DEAD_BINDER_DONE))?;
                        state
                            .out_parcel
                            .write_cmd::<binder::binder_uintptr_t>(&handle)?;
                        Ok(())
                    },
                    || ProcessState::as_self().finish_obituary(),
                ) {
                    log::error!("BR_DEAD_BINDER handshake failed for handle {handle:X}: {e:?}");
                }
            }
            binder::BR_CLEAR_DEATH_NOTIFICATION_DONE => {
                let handle = {
                    let mut state = thread_state.borrow_mut();
                    state.in_parcel.read_cmd::<binder::binder_uintptr_t>()?
                };
                // AOSP drops the weak ref `linkToDeath` took (`IPCThreadState.cpp:1640-1644`).
                ProcessState::as_self().death_clear_done(handle as _);
            }
            binder::BR_FROZEN_BINDER => {
                // `binder_frozen_state_info`: u64 cookie, u32 is_frozen, u32 reserved.
                let (cookie, is_frozen) = {
                    let mut state = thread_state.borrow_mut();
                    let cookie = state.in_parcel.read_cmd::<binder::binder_uintptr_t>()?;
                    let is_frozen = state.in_parcel.read_cmd::<u32>()? != 0;
                    let _reserved = state.in_parcel.read_cmd::<u32>()?;
                    (cookie, is_frozen)
                };
                log::trace!("BR_FROZEN_BINDER: cookie {cookie:X} is_frozen {is_frozen}");

                // Callbacks are not an RPC dispatch; hide the suspended RPC peer from them.
                #[cfg(feature = "rpc")]
                let _rpc_suspended = RpcCallingGuard::suspend();

                let notify = || match u32::try_from(cookie) {
                    Ok(handle) => ProcessState::as_self().frozen_state_changed(handle, is_frozen),
                    Err(_) => log::error!("BR_FROZEN_BINDER cookie {cookie:X} is not a handle"),
                };
                let queue_done = || {
                    let mut state = thread_state.borrow_mut();
                    state
                        .out_parcel
                        .write_cmd::<u32>(&(binder::BC_FREEZE_NOTIFICATION_DONE))?;
                    state
                        .out_parcel
                        .write_cmd::<binder::binder_uintptr_t>(&cookie)
                };
                // Logged, not returned, as the dead-binder handshake; module doc "Driver errors".
                if let Err(e) = drive_frozen_binder_handshake(cookie, notify, queue_done) {
                    log::error!(
                        "BR_FROZEN_BINDER: queue BC_FREEZE_NOTIFICATION_DONE failed: {e:?}"
                    );
                }
            }
            binder::BR_CLEAR_FREEZE_NOTIFICATION_DONE => {
                let cookie = {
                    let mut state = thread_state.borrow_mut();
                    state.in_parcel.read_cmd::<binder::binder_uintptr_t>()?
                };
                log::trace!("BR_CLEAR_FREEZE_NOTIFICATION_DONE: cookie {cookie:X}");
                match u32::try_from(cookie) {
                    Ok(handle) => ProcessState::as_self().freeze_clear_done(handle),
                    Err(_) => log::error!(
                        "BR_CLEAR_FREEZE_NOTIFICATION_DONE cookie {cookie:X} is not a handle"
                    ),
                }
            }
            _ => {
                log::error!("*** BAD COMMAND {cmd} received from Binder driver\n");
                return Err(StatusCode::Unknown);
            }
        };

        Ok(())
    })
}

/// Names the refused command from `stopped_at` (`write_consumed`); module doc "Refused commands".
fn describe_refused_command(out: &mut CommandStream, stopped_at: usize, short: bool) -> String {
    let total = out.data_size();
    if stopped_at >= total {
        return format!("consumed {stopped_at} of {total}");
    }
    let saved = out.data_position();
    let name = |cmd: u32| format!("{} ({cmd:#x})", command_to_str(cmd));
    out.set_data_position(stopped_at);
    let next = match out.read_cmd::<u32>() {
        Ok(cmd) => name(cmd),
        Err(e) => format!("<unreadable: {e}>"),
    };
    let detail = if short {
        let failed = command_ending_at(out, stopped_at)
            .map_or_else(|| format!("<no command ends at {stopped_at}>"), name);
        format!("driver set its return_error at {failed}; stopped before {next}")
    } else {
        format!("driver stopped at {next}")
    };
    out.set_data_position(saved);
    format!("consumed {stopped_at} of {total}; {detail}")
}

/// The command whose payload ends at `end`, walking `4 + _IOC_SIZE(cmd)` bytes from offset 0.
fn command_ending_at(out: &mut CommandStream, end: usize) -> Option<u32> {
    let mut at = 0;
    while at < end {
        out.set_data_position(at);
        let cmd = out.read_cmd::<u32>().ok()?;
        at += 4 + ((cmd >> _IOC_SIZESHIFT) & _IOC_SIZEMASK) as usize;
        if at == end {
            return Some(cmd);
        }
    }
    None
}

/// A `binder_write_read` with no progress; `binder::write_read` fills in the buffers.
fn empty_write_read() -> binder::binder_write_read {
    binder::binder_write_read {
        write_size: 0,
        write_consumed: 0,
        write_buffer: 0,
        read_size: 0,
        read_consumed: 0,
        read_buffer: 0,
    }
}

/// One driver round trip; on a broker, one that lost the thread's connection drops what was read.
fn talk_with_driver(do_receive: bool) -> Result<()> {
    let lost = connections_lost();
    let done = write_read_once(do_receive);
    discard_commands_of_a_lost_connection(lost);
    done
}

/// Empties `in_parcel` after a connection lost since `seen`; module doc "Driver errors".
fn discard_commands_of_a_lost_connection(seen: u64) {
    if connections_lost() == seen {
        return;
    }
    let (deliveries, cleared) = THREAD_STATE.with(|thread_state| {
        let mut state = thread_state.borrow_mut();
        let mut deliveries = Vec::new();
        let mut cleared = Vec::new();
        while !state.in_parcel.is_empty() {
            let Ok(cmd) = state.in_parcel.read_cmd::<u32>() else {
                break;
            };
            if cmd == binder::BR_TRANSACTION || cmd == binder::BR_REPLY {
                match state.in_parcel.read_transaction() {
                    Ok(tr) => deliveries.push(tr),
                    Err(_) => break,
                }
            } else if cmd == binder::BR_CLEAR_DEATH_NOTIFICATION_DONE {
                match state.in_parcel.read_cmd::<binder::binder_uintptr_t>() {
                    Ok(handle) => cleared.push(handle),
                    Err(_) => break,
                }
            } else {
                let argument = ((cmd >> _IOC_SIZESHIFT) & _IOC_SIZEMASK) as usize;
                let at = state.in_parcel.data_position();
                state.in_parcel.set_data_position(at + argument);
            }
        }
        if let Err(e) = state.in_parcel.driver_read_done(0) {
            log::error!("the commands of a lost connection were not dropped: {e}");
        }
        (deliveries, cleared)
    });
    if !deliveries.is_empty() {
        log::warn!(
            "{} deliveries read from a lost connection are dropped",
            deliveries.len()
        );
    }
    for tr in deliveries {
        // SAFETY: a `BR_TRANSACTION` or `BR_REPLY` read from `in_parcel` above, given to nobody.
        drop(unsafe { driver_parcel(&tr) });
    }
    // Listed, not run: this may be a flush under the death lock, which the clear-done takes.
    ProcessState::owe_death_clears(&cleared);
}

/// A read's round trip, then the clear-dones lost connections left owed: no lock is held here.
fn read_from_driver() -> Result<()> {
    let done = talk_with_driver(true);
    #[cfg(feature = "broker")]
    ProcessState::finish_owed_death_clears();
    done
}

/// The round trip of [`talk_with_driver`]; module doc "R1 at specific call sites" for its borrow.
fn write_read_once(do_receive: bool) -> Result<()> {
    use std::io::Write as _;
    THREAD_STATE.with(|thread_state| -> Result<()> {
        let mut thread_state = thread_state.borrow_mut();
        let thread_state = &mut *thread_state;
        let need_read = thread_state.in_parcel.is_empty();
        let receive = do_receive && need_read;
        let write: &[u8] = if !do_receive || need_read {
            thread_state.out_parcel.as_bytes()?
        } else {
            &[]
        };

        if write.is_empty() && !receive {
            return Ok(());
        }

        if !write.is_empty() {
            log::trace!("Sending command to driver:\n{:?}", thread_state.out_parcel);
            log::trace!("need_read: {need_read}, do_receive: {do_receive}");
        }

        ensure_thread_exit_guard(&thread_state.driver);

        // Lent only when empty: unread commands in `in_parcel` stay put otherwise.
        let read: &mut [u8] = if receive {
            thread_state.in_parcel.driver_read_buffer()
        } else {
            &mut []
        };
        let mut bwr = empty_write_read();
        // SAFETY: `out_parcel` frees buffers only through `free_buffer` (`sys` module doc).
        let res = unsafe { write_read_retrying(&thread_state.driver, write, read, &mut bwr) };

        if receive {
            let filled = if res.is_ok() {
                bwr.read_consumed as _
            } else {
                0
            };
            thread_state.in_parcel.driver_read_done(filled)?;
        }

        if let Err(errno) = res {
            // A bad command fails the whole ioctl, so caller bugs surface here, not below.
            let detail = describe_refused_command(
                &mut thread_state.out_parcel,
                bwr.write_consumed as _,
                false,
            );
            log::error!(
                "binder::write_read() error : {errno}; {detail}; \
                 this thread's connection to the driver may no longer work"
            );
            let consumed = bwr.write_consumed as usize;
            if consumed == thread_state.out_parcel.data_size() {
                // Every command was applied, so none is resent; module doc "Refused commands".
                if consumed > 0 {
                    thread_state.out_parcel.set_data_size(0)?;
                    thread_state.out_flush_epoch += 1;
                }
            } else if consumed > 0 {
                // stderr, not `log` (a consumer may have no logger); `eprintln!` panics on EPIPE.
                let _ = writeln!(
                    std::io::stderr(),
                    "rsbinder FATAL: driver applied the write buffer up to a refused command —\n\
                     resending would apply the commands before it twice; dropping\n\
                     them would rewind the marks callers hold\n\
                     {detail}\nQueued commands:\n{:?}",
                    thread_state.out_parcel
                );
                // Same desync as the short write below; module doc "Refused commands".
                std::process::abort();
            }
            // As AOSP; an in-flight call's BR_REPLY still comes (module doc "Driver errors").
            return Err(errno_status(errno));
        }

        log::trace!(
            "write consumed: {} of {}, read consumed: {} of {}",
            bwr.write_consumed,
            bwr.write_size,
            bwr.read_consumed,
            bwr.read_size
        );

        if bwr.write_consumed > 0 {
            if bwr.write_consumed < thread_state.out_parcel.data_size() as _ {
                let detail = describe_refused_command(
                    &mut thread_state.out_parcel,
                    bwr.write_consumed as _,
                    true,
                );
                // stderr, not `log` (a consumer may have no logger); `eprintln!` panics on EPIPE.
                let _ = writeln!(
                    std::io::stderr(),
                    "rsbinder FATAL: driver did not consume the write buffer — {detail}\n\
                     The remainder was never seen by the kernel, so the reference\n\
                     counts and buffer ownership this process believes in are no\n\
                     longer the kernel's. Queued commands:\n{:?}",
                    thread_state.out_parcel
                );
                // Abort like AOSP: a caught panic would resume on the desynced stream.
                std::process::abort();
            }
            thread_state.out_parcel.set_data_size(0)?;
            thread_state.out_flush_epoch += 1;
        }

        if bwr.read_consumed > 0 {
            log::trace!(
                "Received commands from driver:\n{:?}",
                thread_state.in_parcel
            );
        }

        Ok(())
    })
}

fn get_and_execute_command() -> Result<()> {
    read_from_driver()?;

    let cmd = THREAD_STATE.with(|thread_state| -> Result<i32> {
        thread_state.borrow_mut().in_parcel.read_cmd::<i32>()
    })?;
    execute_command(cmd)?;

    Ok(())
}

pub(crate) fn flush_commands() -> Result<()> {
    talk_with_driver(false)?;

    THREAD_STATE.with(|thread_state| -> Result<()> {
        if thread_state.borrow().out_parcel.data_size() > 0 {
            talk_with_driver(false)?;
        }

        if thread_state.borrow().out_parcel.data_size() > 0 {
            log::warn!("self.out_parcel.len() > 0 after flush_commands()");
        }

        Ok(())
    })
}

/// Where [`queue_cmd`] put a command.
enum Queued {
    /// In this thread's `out_parcel`; the caller flushes it as it needs.
    InThreadState,
    /// `THREAD_STATE` was torn down, so it went to the driver on its own and needs no flush.
    SentDirectly,
}

/// Write one command with `build` into `out_parcel` (after teardown: module doc "Thread exit").
fn queue_cmd(fallback: bool, build: impl Fn(&mut CommandStream) -> Result<()>) -> Result<Queued> {
    match THREAD_STATE.try_with(|thread_state| build(&mut thread_state.borrow_mut().out_parcel)) {
        Ok(written) => written.map(|()| Queued::InThreadState),
        Err(_) if fallback => write_without_thread_state_with(build).map(|()| Queued::SentDirectly),
        Err(_) => Err(StatusCode::InvalidOperation),
    }
}

/// One command of two words, as `inc_*` and `dec_*` write them.
fn write_handle_cmd(out: &mut CommandStream, cmd: u32, handle: u32) -> Result<()> {
    out.write_cmd::<u32>(&cmd)?;
    out.write_cmd::<u32>(&handle)
}

/// Queues `BC_ACQUIRE`. A queued command counts as sent, as in AOSP `incStrongHandle`: a
/// flush that fails leaves it applied or still queued, and either way the proxy this backs
/// sends the `BC_RELEASE` after it. `InvalidOperation` once `THREAD_STATE` is torn down.
pub(crate) fn inc_strong_handle(handle: u32) -> Result<()> {
    log::trace!("inc_strong_handle: {handle}");
    let queued = queue_cmd(false, |out| {
        write_handle_cmd(out, binder::BC_ACQUIRE, handle)
    })?;
    if let Queued::InThreadState = queued {
        // `talk_with_driver` logged a failure; the command stands either way (see above).
        let _ = flush_if_needed();
    }
    Ok(())
}

// `THREAD_STATE` torn down at thread exit: write one command directly, then exit the thread again.
fn write_without_thread_state_with(
    build: impl FnOnce(&mut CommandStream) -> Result<()>,
) -> Result<()> {
    let mut out = CommandStream::new();
    build(&mut out)?;
    let driver = ProcessState::as_self().driver();
    let write = out.as_bytes()?;
    #[cfg(feature = "broker")]
    if let Some(broker) = crate::broker_driver::active() {
        // SAFETY: one command, and no transaction: nothing is read through an address.
        let sent = unsafe { broker.write_for_ended_thread(write) };
        exit_thread(&driver, " after thread-local teardown");
        return sent.map_err(|errno| {
            log::error!("a command to the broker after thread-local teardown: {errno}");
            errno_status(errno)
        });
    }
    let mut bwr = empty_write_read();
    // SAFETY: one command; a `BC_FREE_BUFFER` here comes from `free_buffer` (`sys` module doc).
    if let Err(errno) = unsafe { write_read_retrying(&driver, write, &mut [], &mut bwr) } {
        log::error!("binder::write_read() after thread-local teardown: {errno}");
        return Err(errno_status(errno));
    }
    exit_thread(&driver, " after thread-local teardown");
    Ok(())
}

/// Queues `BC_RELEASE`; after `THREAD_STATE`'s teardown, sends it on its own.
pub(crate) fn dec_strong_handle(handle: u32) -> Result<()> {
    log::trace!("dec_strong_handle: {handle}");
    let queued = queue_cmd(true, |out| {
        write_handle_cmd(out, binder::BC_RELEASE, handle)
    })?;
    if let Queued::InThreadState = queued {
        flush_if_needed()?;
    }
    Ok(())
}

/// Queues `BC_DECREFS`; after `THREAD_STATE`'s teardown, sends it on its own.
pub(crate) fn dec_weak_handle(handle: u32) -> Result<()> {
    log::trace!("dec_weak_handle: {handle}");
    let queued = queue_cmd(true, |out| {
        write_handle_cmd(out, binder::BC_DECREFS, handle)
    })?;
    if let Queued::InThreadState = queued {
        flush_if_needed()?;
    }
    Ok(())
}

pub(crate) fn flush_if_needed() -> Result<bool> {
    THREAD_STATE.with(|thread_state| -> Result<bool> {
        {
            let thread_state = thread_state.borrow();
            if thread_state.is_looper || thread_state.is_flushing {
                return Ok(false);
            }
        }

        // Reset is_flushing on every exit, or later flushes wedge; no borrow held across (R1).
        struct FlushGuard;
        impl Drop for FlushGuard {
            fn drop(&mut self) {
                THREAD_STATE.with(|ts| ts.borrow_mut().is_flushing = false);
            }
        }

        thread_state.borrow_mut().is_flushing = true;
        let _guard = FlushGuard;
        flush_commands()?;

        Ok(true)
    })
}

pub(crate) fn _handle_commands() -> Result<()> {
    while {
        get_and_execute_command()?;

        THREAD_STATE.with(|thread_state| -> bool { !thread_state.borrow().in_parcel.is_empty() })
    } {
        flush_commands()?;
    }
    Ok(())
}

pub(crate) fn check_interface(reader: &mut Parcel, descriptor: &str) -> Result<bool> {
    let mut strict_policy: i32 = reader.read()?;

    THREAD_STATE.with(|thread_state| -> Result<()> {
        let mut thread_state = thread_state.borrow_mut();

        if (thread_state.last_transaction_binder_flags() & FLAG_ONEWAY) != 0 {
            strict_policy = 0;
        }
        thread_state.set_strict_mode_policy(strict_policy);
        Ok(())
    })?;

    reader.update_work_source_request_header_pos();
    let work_source: i32 = reader.read()?;
    set_calling_work_source_uid_without_propagation(work_source as _);

    if crate::sdk_at_least(30) {
        let header: u32 = reader.read()?;
        if header != INTERFACE_HEADER {
            log::error!("Expecting header {INTERFACE_HEADER:#x} but found {header:#x}.");
            return Ok(false);
        }
    }

    match crate::parcelable::read_string16_matches(reader, descriptor)? {
        Ok(()) => Ok(true),
        Err(parcel_interface) => {
            log::error!("check_interface() expected '{descriptor}' but read '{parcel_interface}'");
            Ok(false)
        }
    }
}

pub(crate) fn transact(
    handle: u32,
    code: u32,
    data: &Parcel,
    mut flags: u32,
) -> Result<Option<Parcel>> {
    flags |= TF_ACCEPT_FDS;

    // Checked before queuing, unlike AOSP: see module doc "Dispatch notes".
    if (flags & TF_ONE_WAY) == 0 {
        match call_restriction() {
            CallRestriction::ErrorIfNotOneway => {
                error!("Process making non-oneway call (code: {code}) but is restricted.")
            }
            CallRestriction::FatalIfNotOneway => {
                panic!("Process may not make non-oneway calls (code: {code}).");
            }
            _ => (),
        }
    }

    // The queued BC_TRANSACTION points into `data`: rewind it if the flush fails.
    let queued_at = THREAD_STATE.with(|thread_state| -> Result<(u64, usize)> {
        let mut thread_state = thread_state.borrow_mut();
        let queued_at = thread_state.unflushed_mark();
        thread_state.write_transaction_data(
            binder::BC_TRANSACTION,
            flags,
            handle,
            code,
            data,
            &0,
        )?;
        Ok(queued_at)
    })?;

    let waited = if (flags & TF_ONE_WAY) == 0 {
        wait_for_response(UntilResponse::Reply)
    } else {
        wait_for_response(UntilResponse::TransactionComplete)
    };
    match waited {
        Ok(reply) => Ok(reply),
        Err(e) => {
            THREAD_STATE
                .with(|thread_state| discard_unflushed_commands(thread_state, queued_at, false));
            Err(e)
        }
    }
}

/// A flush no wait follows; on a broker, what was made for its commands there is dropped.
fn flush_unwaited() -> Result<()> {
    #[cfg(feature = "broker")]
    return crate::broker_driver::unwaited(|| talk_with_driver(false));
    #[cfg(not(feature = "broker"))]
    talk_with_driver(false)
}

/// Rewinds `out_parcel` to `queued_at`; `retry_flush` is `BC_REPLY` only. See module doc.
fn discard_unflushed_commands(
    thread_state: &RefCell<ThreadState>,
    queued_at: (u64, usize),
    retry_flush: bool,
) {
    if retry_flush {
        if let Err(e) = flush_unwaited() {
            log::warn!("flush after failed reply also failed: {e}");
        }
    }
    if let Some(dropped) = thread_state.borrow_mut().rewind_to(queued_at) {
        log::error!(
            "discarded {dropped} unflushed out_parcel bytes that reference released memory"
        );
    }
}

/// The parcel over the buffer the driver delivered with `tr`; dropping it calls `free_buffer`.
///
/// # Safety
///
/// `tr` is a `BR_TRANSACTION` or `BR_REPLY` this thread has just read, so its buffer is the
/// driver's, unshared and live until freed, which is `Parcel::from_driver_buffer`'s contract.
unsafe fn driver_parcel(tr: &TransactionData) -> Parcel {
    // SAFETY: the caller's contract, as above.
    unsafe {
        Parcel::from_driver_buffer(
            tr.buffer as _,
            tr.data_size as _,
            tr.offsets as _,
            tr.offsets_count(),
            free_buffer,
        )
    }
}

/// Gives back a delivered buffer no parcel took, as [`driver_parcel`]'s drop would.
fn free_driver_buffer(tr: &TransactionData) -> Result<()> {
    free_buffer(
        None,
        tr.buffer,
        tr.data_size as _,
        tr.offsets,
        tr.offsets_count(),
    )
}

// A parcel's fds are closed by its `Drop` before this runs (parcel module doc "Kernel fds").
fn free_buffer(
    _: Option<&Parcel>,
    data: binder_uintptr_t,
    _: usize,
    _: binder_uintptr_t,
    _: usize,
) -> Result<()> {
    let queued = queue_cmd(true, |out| {
        out.write_cmd::<u32>(&binder::BC_FREE_BUFFER)?;
        out.write_cmd::<binder_uintptr_t>(&data)
    })?;
    if let Queued::InThreadState = queued {
        flush_if_needed()?;
    }
    Ok(())
}

pub(crate) fn query_interface(handle: u32) -> Result<String> {
    // Android 10's C service manager answers no INTERFACE_TRANSACTION (AOSP `svcmgr_handler`).
    #[cfg(target_os = "android")]
    if handle == 0 && !crate::sdk_at_least(30) {
        return Ok("android.os.IServiceManager".to_owned());
    }

    let data = Parcel::new();
    crate::binder::read_interface_reply(transact(handle, INTERFACE_TRANSACTION, &data, 0)?)
}

pub(crate) fn ping_binder(handle: u32) -> Result<()> {
    let data = Parcel::new();
    let _reply = transact(handle, PING_TRANSACTION, &data, 0)?;
    Ok(())
}

/// A looper's turns in a row that failed with its broker connection lost; an `Ok` one ends the row.
#[derive(Default)]
struct Losses(u32);

impl Losses {
    /// Counts a turn: `true` if it failed with a lost connection to make again, not to leave on.
    fn retry(&mut self, done: &Result<()>, lost: bool) -> bool {
        match (done, lost) {
            (Ok(()), _) => self.0 = 0,
            (Err(_), true) => self.0 += 1,
            (Err(_), false) => {}
        }
        done.is_err() && lost && self.0 < 2
    }
}

pub(crate) fn join_thread_pool(is_main: bool) -> Result<()> {
    THREAD_STATE.with(|thread_state| -> Result<()> {
        log::debug!(
            "**** THREAD {:?} (PID {}) IS JOINING THE THREAD POOL",
            std::thread::current().id(),
            std::process::id()
        );

        ProcessState::as_self()
            .current_threads
            .fetch_add(1, Ordering::SeqCst);

        // Decrement on every exit, `?` included, or `current_threads` stays inflated.
        struct ThreadCountGuard;
        impl Drop for ThreadCountGuard {
            fn drop(&mut self) {
                ProcessState::as_self()
                    .current_threads
                    .fetch_sub(1, Ordering::SeqCst);
            }
        }
        let _thread_count_guard = ThreadCountGuard;

        let looper = if is_main {
            binder::BC_ENTER_LOOPER
        } else {
            binder::BC_REGISTER_LOOPER
        };

        {
            let mut thread_state = thread_state.borrow_mut();
            thread_state.out_parcel.write_cmd::<u32>(&looper)?;
            thread_state.is_looper = true;
        }

        let result;
        let mut seen = connections_lost();
        let mut losses = Losses::default();

        loop {
            if thread_state.borrow_mut().is_process_pending_derefs() {
                process_pending_derefs()?;
            }
            let done = get_and_execute_command();
            let lost = connections_lost() != seen;
            seen = connections_lost();
            let retry = losses.retry(&done, lost);
            if let Err(e) = done {
                match e {
                    // On a broker: the next read makes a connection, on which it is a looper again.
                    _ if retry => {
                        log::warn!("the thread's connection to the broker was lost: {e}");
                    }
                    StatusCode::TimedOut if !is_main => {
                        result = e;
                        break;
                    }
                    StatusCode::Errno(errno)
                        if errno == -(rustix::io::Errno::CONNREFUSED.raw_os_error()) =>
                    {
                        result = e;
                        break;
                    }
                    _ => {
                        // Other errors leave too, not abort: the pool can spawn a replacement.
                        log::error!(
                            "get_and_execute_command() returned unexpected error {e}; \
                             leaving the thread pool"
                        );
                        result = e;
                        break;
                    }
                }
            }
        }
        log::debug!(
            "**** THREAD {:?} (PID {}) IS LEAVING THE THREAD POOL err={}\n",
            std::thread::current().id(),
            std::process::id(),
            result
        );

        {
            let mut thread_state = thread_state.borrow_mut();
            // Flag first: a stuck `is_looper` would stop `flush_if_needed` for good.
            thread_state.is_looper = false;
            thread_state
                .out_parcel
                .write_cmd::<u32>(&binder::BC_EXIT_LOOPER)?;
        }

        talk_with_driver(false)?;
        // `_thread_count_guard` decrements `current_threads` on drop.
        Ok(())
    })
}

/// Queues `BC_CLEAR_DEATH_NOTIFICATION`; counted in the pin ledger even if the write fails.
pub(crate) fn clear_death_notification(handle: u32) -> Result<()> {
    log::trace!("clear_death_notification: {handle}");
    // Counted before the driver can see it, so its done never arrives first.
    ProcessState::note_death_clear(handle);
    // A `ProxyHandle` dropped at thread exit calls this after teardown: the fallback.
    queue_cmd(true, |out| {
        write_handle_cookie(out, binder::BC_CLEAR_DEATH_NOTIFICATION, handle)
    })
    .map(drop)
}

/// `binder_handle_cookie` with cookie = handle; AOSP writes the `BpBinder` pointer instead.
fn write_handle_cookie(out: &mut CommandStream, cmd: u32, handle: u32) -> Result<()> {
    out.write_cmd::<u32>(&cmd)?;
    out.write_cmd::<u32>(&handle)?;
    out.write_cmd::<binder::binder_uintptr_t>(&(handle as _))
}

/// Writes one command with `build` and flushes it; `Err` only if the kernel never got it (rewound).
fn send_flushed(
    cmd: u32,
    handle: u32,
    build: impl Fn(&mut CommandStream) -> Result<()>,
) -> Result<()> {
    log::trace!("{}: {handle}", command_to_str(cmd));
    // `try_with`: a call from a TLS destructor must fail, not panic under the registry lock.
    THREAD_STATE
        .try_with(|thread_state| -> Result<()> {
            // Alone in its write, so a refusal cannot abort (module doc "Refused commands").
            if thread_state.borrow().out_parcel.data_size() > 0 {
                flush_commands()?;
            }
            let mark = thread_state.borrow().unflushed_mark();
            let rewind = || thread_state.borrow_mut().rewind_to(mark).is_some();
            let written = build(&mut thread_state.borrow_mut().out_parcel);
            if let Err(err) = written {
                rewind();
                return Err(err);
            }
            match flush_commands() {
                // A pending `return_error` makes the driver succeed without consuming anything.
                Ok(()) if rewind() => Err(StatusCode::InvalidOperation),
                Ok(()) => Ok(()),
                Err(err) if rewind() => Err(err),
                Err(err) => {
                    log::warn!("flush after {}({handle}): {err:?}", command_to_str(cmd));
                    Ok(())
                }
            }
        })
        .unwrap_or(Err(StatusCode::InvalidOperation))
}

/// `BC_REQUEST_DEATH_NOTIFICATION`, flushed; only `death::DeathRegistry` decides when.
pub(crate) fn send_death_request(handle: u32) -> Result<()> {
    let cmd = binder::BC_REQUEST_DEATH_NOTIFICATION;
    send_flushed(cmd, handle, |out| write_handle_cookie(out, cmd, handle))
}

/// `BC_REQUEST_FREEZE_NOTIFICATION`, flushed; only `freeze::FreezeRegistry` decides when.
pub(crate) fn send_freeze_request(handle: u32) -> Result<()> {
    let cmd = binder::BC_REQUEST_FREEZE_NOTIFICATION;
    send_flushed(cmd, handle, |out| write_handle_cookie(out, cmd, handle))
}

/// `BC_INCREFS`, flushed, for the proxy cache's pin: see the module doc of `process_state`,
/// "Proxy cache slow path". `Err` only if the kernel never got it, so no pin is owed.
pub(crate) fn send_weak_pin(handle: u32) -> Result<()> {
    let cmd = binder::BC_INCREFS;
    send_flushed(cmd, handle, |out| {
        out.write_cmd::<u32>(&cmd)?;
        out.write_cmd::<u32>(&handle)
    })
}

/// [`flush_commands`] unless `THREAD_STATE` is torn down; the fallback writer already sent.
pub(crate) fn flush_commands_if_alive() -> Result<()> {
    match THREAD_STATE.try_with(|_| ()) {
        Ok(()) => flush_commands(),
        Err(_) => Ok(()),
    }
}

/// Queues `BC_CLEAR_FREEZE_NOTIFICATION`, counted for the pin ledger first, as the death clear.
pub(crate) fn clear_freeze_notification(handle: u32) -> Result<()> {
    log::trace!("clear_freeze_notification: {handle}");
    ProcessState::note_freeze_clear(handle);
    // A `ProxyHandle` dropped at thread exit calls this after teardown: the fallback.
    queue_cmd(true, |out| {
        write_handle_cookie(out, binder::BC_CLEAR_FREEZE_NOTIFICATION, handle)
    })
    .map(drop)
}

/// The caller of the transaction this thread is handling: pid, uid and,
/// where the kernel sent one, the SELinux security context.
///
/// Built by [`CallingContext::current`]; the fields are read-only data.
/// More fields may be added, so the type is `#[non_exhaustive]`.
#[derive(Debug)]
#[non_exhaustive]
pub struct CallingContext {
    pub pid: binder::pid_t,
    pub uid: binder::uid_t,
    pub sid: Option<CString>,
}

impl CallingContext {
    /// The caller of the transaction this thread is handling, read at the
    /// time of the call.
    ///
    /// Inside a kernel binder transaction this is the kernel-delivered
    /// sender (`sid` only when the target asked for it with
    /// [`BinderFeatures::set_requesting_sid`](crate::BinderFeatures)); inside an
    /// RPC transaction it is the peer's identity, with no `sid`. Outside
    /// any transaction, or in a process that has not initialized
    /// [`ProcessState`], it is this process (`getpid`, `getuid`), as AOSP
    /// `IPCThreadState::getCallingPid` / `getCallingUid` answer there.
    ///
    /// Take it inside the handler: a value stored and read later still
    /// names the caller of the call that made it.
    ///
    /// On a thread or task the handler started it is this process too, which
    /// an authorization check cannot tell from a caller of the same uid:
    /// [`calling_caller`] is `None` there.
    pub fn current() -> CallingContext {
        // An in-flight RPC transaction wins (pure-RPC safe); RPC carries no SELinux `sid`.
        if let Some((uid, pid)) = rpc_calling() {
            return CallingContext {
                pid,
                uid,
                sid: None,
            };
        }
        let kernel = kernel_transaction(|transaction| CallingContext {
            pid: transaction.calling_pid,
            uid: transaction.calling_uid,
            sid: transaction.calling_sid.clone(),
        });
        // Outside a transaction, a pure-RPC process included: the self identity.
        kernel.unwrap_or_else(|| {
            log::debug!("CallingContext::current() called outside of transaction");
            CallingContext {
                pid: own_pid(),
                uid: own_uid(),
                sid: None,
            }
        })
    }
}

pub(crate) fn is_handling_transaction() -> bool {
    // An in-flight RPC transaction counts, detected without forcing `THREAD_STATE`.
    rpc_calling().is_some() || kernel_transaction(|_| ()).is_some()
}

/// `read` of the kernel transaction in hand; `None` outside one or before `ProcessState` (R1).
fn kernel_transaction<R>(read: impl FnOnce(&TransactionState) -> R) -> Option<R> {
    if !ProcessState::is_initialized() {
        return None;
    }
    THREAD_STATE.with(|thread_state| thread_state.borrow().transaction.as_ref().map(read))
}

/// This process's pid: the caller outside any transaction, as AOSP `clearCaller` sets it.
pub(crate) fn own_pid() -> binder::pid_t {
    rustix::process::getpid().as_raw_nonzero().get() as binder::pid_t
}

/// This process's uid, as [`own_pid`].
pub(crate) fn own_uid() -> binder::uid_t {
    rustix::process::getuid().as_raw()
}

/// SELinux security context of the caller for the current in-flight
/// `BR_TRANSACTION`, when present.
///
/// `Some` is only ever returned on a host where SELinux is available
/// (Android, or Linux with a mounted selinuxfs), while the current thread is
/// dispatching a transaction targeting a binder constructed with
/// `BinderFeatures { set_requesting_sid: true, .. }`, or targeting the
/// context manager registered by
/// [`ProcessState::become_context_manager`](crate::ProcessState::become_context_manager),
/// which on such a host registers it with `FLAT_BINDER_FLAG_TXN_SECURITY_CTX`.
/// The kernel then delivers the request via `BR_TRANSACTION_SEC_CTX` and rsbinder copies
/// the null-terminated SELinux context (e.g. `u:r:system_server:s0`) into
/// the returned `CString`.
///
/// The driver copies the context's `len` bytes to the end of the transaction
/// buffer, pads them to 8 bytes without writing the padding, and delivers
/// neither `len` nor where the buffer ends (`binder_transaction`,
/// android17-6.18 `binder.c`). SELinux counts the NUL in `len`
/// (`context_struct_to_string`), so its context ends at the first NUL. Smack
/// (`smack_to_secctx`) and AppArmor (`apparmor_label_to_secctx`) do not, so
/// their label is followed by stale padding and then by whatever the buffer
/// area holds next, and its end cannot be found. rsbinder therefore keeps a
/// context only where SELinux is available, the same check
/// `become_context_manager` makes, and returns `None` elsewhere.
///
/// The copy is made by `process_vm_readv(2)` on the process's own pid, never
/// by a load from the receive mapping: the driver installs pages only for
/// the transaction's buffer, which the receiver cannot size, and a load from
/// a page it has not installed raises `SIGBUS` (`binder_vm_fault`). For the
/// syscall such a page ends the copy with `EFAULT`, and the sid is `None`.
/// The copy is made when the transaction arrives, before the handler runs,
/// and only for a binder that requested the context. It costs a `getpid(2)`
/// and one `process_vm_readv` for each page the context touches (two when it
/// crosses a page boundary); the first read takes the bytes from the context
/// to the end of its page, so it copies at most one page (16 KiB on a
/// 16 KiB-page device) into a buffer of that size.
///
/// `process_vm_readv` must be allowed by the process's seccomp filter.
/// bionic's `SECCOMP_*.TXT` lists (android17-release) do not block it. A
/// filter that answers it with an errno (`SECCOMP_RET_ERRNO`) makes the sid
/// `None`. A filter that kills on it (`SECCOMP_RET_KILL_THREAD`/`_PROCESS`)
/// terminates the thread or the process on the first `BR_TRANSACTION_SEC_CTX`,
/// and one that traps (`SECCOMP_RET_TRAP`) raises `SIGSYS` there, whose
/// default action terminates the process.
///
/// Returns `None` when:
/// - The thread is not currently dispatching a binder transaction.
/// - The transaction was delivered as plain `BR_TRANSACTION` (caller's
///   binder did not request the security context).
/// - The transaction came over the RPC transport (RPC has its own
///   `PeerIdentity` model — see `rsbinder::rpc::PeerIdentity`).
/// - SELinux is not available (for example a Smack or AppArmor host). A
///   binder built with `set_requesting_sid` then does not request the context.
/// - The copy failed: `process_vm_readv` returned an error (a seccomp
///   filter's `SECCOMP_RET_ERRNO` included), or
///   no NUL came before an unreadable page or the end of the receive mapping.
///
/// Equivalent to AOSP `IPCThreadState::getCallingSid()` (libbinder
/// `frameworks/native/libs/binder/IPCThreadState.cpp`) and Android Rust
/// `libbinder_rs::ThreadState::with_calling_sid` (rsbinder returns an
/// owned `CString` instead of taking a `&CStr` callback — the context is
/// copied out of the transaction buffer when the transaction arrives, and
/// each call returns a clone of that copy, so it stays valid after the
/// buffer is freed).
///
pub fn get_calling_sid() -> Option<CString> {
    // RPC has no SELinux context; return early without forcing `THREAD_STATE`.
    if rpc_calling().is_some() {
        return None;
    }
    kernel_transaction(|tr| tr.calling_sid.clone()).flatten()
}

/// PID of the caller for the current in-flight binder transaction.
///
/// Returns the sender PID delivered by the kernel via
/// `binder_transaction_data.sender_pid` when this thread is dispatching a
/// `BR_TRANSACTION` / `BR_TRANSACTION_SEC_CTX`, and this process's own
/// pid (`getpid(2)`) when not handling a transaction — AOSP
/// `IPCThreadState::getCallingPid()`, whose `clearCaller()` sets
/// `mCallingPid = getpid()` (`IPCThreadState.cpp`). A call that never
/// crossed a process boundary is this process calling itself.
///
/// Convenience wrapper around `CallingContext::current().pid` for the
/// common case where only the PID is needed — avoids the
/// `Option<CString>` allocation of the full context.
pub fn get_calling_pid() -> binder::pid_t {
    // An RPC caller's pid (`-1` without one) wins, read without forcing `THREAD_STATE`.
    if let Some((_, pid)) = rpc_calling() {
        return pid;
    }
    kernel_transaction(|tr| tr.calling_pid).unwrap_or_else(own_pid)
}

/// UID of the caller for the current in-flight binder transaction.
///
/// Returns the sender UID delivered by the kernel via
/// `binder_transaction_data.sender_euid` when this thread is dispatching
/// a `BR_TRANSACTION` / `BR_TRANSACTION_SEC_CTX`, and this process's own
/// uid (`getuid(2)`) when not handling a transaction — AOSP
/// `IPCThreadState::getCallingUid()` returns `getuid()` whenever no
/// caller is recorded. An in-process call, or a check made on a thread
/// the transaction did not arrive on, therefore reads as this process,
/// never as root.
///
/// Convenience wrapper around `CallingContext::current().uid` for the
/// common case where only the UID is needed.
///
/// Note: this is the *kernel-delivered* sender UID. To temporarily
/// replace it for a nested outbound call (the AOSP
/// `clearCallingIdentity` pattern), see [`clear_calling_identity`] and
/// [`restore_calling_identity`].
///
/// # RPC transports (Plan 2-16 Phase B)
///
/// Over a **Unix-domain RPC** connection this returns the kernel-vouched
/// peer uid (`SO_PEERCRED` on Linux/Android, `getpeereid` on macOS/BSD) —
/// so a hand-rolled uid ACL runs transport-agnostically on kernel binder
/// *and* Unix RPC. The granularity is **connection-level**, not
/// per-method (an RPC connection is opened once by one peer process).
///
/// Over RPC transports that carry **no** uid (`Vsock` cid, TLS
/// `Certificate`, `Anonymous`) this returns a **fail-closed sentinel**
/// (`u32::MAX`, never `0`/root and never a real privileged uid) — uid is
/// the wrong authorization basis there; use `PeerIdentity` /
/// `RpcServer::set_authorizer` instead. `@EnforcePermission` over RPC is
/// always denied regardless of uid (Plan 2-16 Phase A).
pub fn get_calling_uid() -> binder::uid_t {
    // An RPC uid wins (fail-closed sentinel on non-uid transports), pure-RPC safe.
    if let Some((uid, _)) = rpc_calling() {
        return uid;
    }
    kernel_transaction(|tr| tr.calling_uid).unwrap_or_else(own_uid)
}

/// Temporarily override the kernel-delivered calling identity with the
/// current process's own uid/pid, and return an opaque token that
/// [`restore_calling_identity`] uses to reverse the override.
///
/// Mirrors AOSP `IPCThreadState::clearCallingIdentity()`
/// (`frameworks/native/libs/binder/IPCThreadState.cpp:562`). Typical use
/// is server-side: a transaction handler that needs to make an outgoing
/// binder call to another service "as itself" rather than as the original
/// caller, to avoid leaking the caller's privileges into a downstream
/// permission check (or, conversely, to *deliberately* drop a privileged
/// caller's identity before delegating).
///
/// ```text
/// // Inside Transactable::transact:
/// let token = clear_calling_identity();
/// let result = downstream_service.do_something(...);
/// restore_calling_identity(token);
/// ```
///
/// The returned token packs `(has_explicit_identity, calling_uid,
/// calling_pid)` into 64 bits using the AOSP bit layout
/// (`packCallingIdentity` in IPCThreadState.cpp). The SELinux SID is
/// **not** preserved — matching the AOSP comment "ignore mCallingSid for
/// legacy reasons". After [`restore_calling_identity`], `get_calling_sid`
/// returns `None`.
///
/// # Behavior outside a transaction
///
/// Changes nothing and returns the token of this process's own uid and
/// pid, which is what AOSP returns there: its flat `IPCThreadState`
/// fields hold the process's own identity between transactions. Restoring
/// that token inside a kernel transaction makes this process the caller,
/// as a clear does; no token this function returns names a uid other than
/// the caller's or this process's.
///
/// # Behavior during an RPC transaction
///
/// **Also a no-op, and the RPC peer stays visible.** While an RPC
/// calling context is installed this function returns the same token of
/// this process's own identity and changes nothing; any kernel transaction
/// below it on the stack belongs to an outer frame. [`get_calling_uid`] /
/// [`get_calling_pid`] keep answering for the peer, so the AOSP idiom
/// `let t = clear_calling_identity(); …; restore_calling_identity(t);`
/// drops nothing over RPC. The 64-bit token cannot carry a `PeerIdentity`
/// back. Authorize an RPC caller through [`calling_caller`] or
/// `RpcServer::set_authorizer` instead.
pub fn clear_calling_identity() -> i64 {
    let own = || pack_calling_identity(false, own_uid(), own_pid());
    // An RPC dispatch is innermost: the kernel transaction under it is an outer frame's.
    if rpc_calling().is_some() || !ProcessState::is_initialized() {
        return own();
    }
    THREAD_STATE.with(|thread_state| {
        let mut thread_state = thread_state.borrow_mut();
        let Some(ref mut tr) = thread_state.transaction else {
            return own();
        };
        let token = pack_calling_identity(tr.has_explicit_identity, tr.calling_uid, tr.calling_pid);
        // AOSP `clearCaller()`: own uid/pid, SID dropped ("expensive to lookup").
        tr.calling_uid = own_uid();
        tr.calling_pid = own_pid();
        tr.calling_sid = None;
        tr.has_explicit_identity = true;
        token
    })
}

/// Reverse a previous [`clear_calling_identity`] by unpacking the token
/// and writing the saved uid/pid/has_explicit back into the current
/// transaction's calling identity.
///
/// Mirrors AOSP `IPCThreadState::restoreCallingIdentity(int64_t)`
/// (`IPCThreadState.cpp:645`). The SELinux SID is left as `None` because
/// the token has no room to preserve it ("not enough data to restore" —
/// same as AOSP). Callers needing both UID/PID and SID restoration must
/// save the SID separately before clearing.
///
/// # When this is a no-op
///
/// Under the same two conditions in which [`clear_calling_identity`]
/// changes nothing — outside a kernel transaction, and during an RPC
/// dispatch. The token is discarded.
///
/// # Token mismatch
///
/// rsbinder does **not** validate that `token` came from a matching
/// `clear_calling_identity()` call on the same thread/transaction — same
/// trust model as AOSP. Passing a forged or stale token simply sets the
/// fields to whatever the token decodes to. The `RAII` guard pattern
/// (caller wraps `clear`/`restore` in a `Drop` impl) is recommended; see
/// AOSP `IPCThreadState::CallingIdentityScope` for the C++ analogue.
pub fn restore_calling_identity(token: i64) {
    // Same gate as `clear_calling_identity`: under RPC the token names this process.
    if rpc_calling().is_some() || !ProcessState::is_initialized() {
        return;
    }
    THREAD_STATE.with(|thread_state| {
        let mut thread_state = thread_state.borrow_mut();
        let Some(ref mut tr) = thread_state.transaction else {
            return;
        };
        tr.calling_uid = unpack_calling_uid(token);
        tr.calling_pid = unpack_calling_pid(token);
        tr.has_explicit_identity = unpack_has_explicit_identity(token);
        tr.calling_sid = None;
    })
}

/// Linux scheduler policy of the current thread, as reported by the
/// kernel via `sched_getscheduler(0)`. Debug helper to confirm that
/// `FLAT_BINDER_FLAG_INHERIT_RT` actually lifted the worker thread into
/// SCHED_FIFO / SCHED_RR for the transaction.
///
/// Values match `<linux/sched.h>` / `libc::SCHED_*` constants:
///
///   * `0` = `SCHED_NORMAL` (a.k.a. `SCHED_OTHER`)
///   * `1` = `SCHED_FIFO`
///   * `2` = `SCHED_RR`
///   * `3` = `SCHED_BATCH`
///   * `5` = `SCHED_IDLE`
///   * `6` = `SCHED_DEADLINE`
///
/// Linux + Android only — on macOS this returns `Err(InvalidOperation)`
/// because `SCHED_*` policies are a Linux/Android concept. Inside an
/// `on_transact` body on Linux/Android, the returned value is the policy
/// the kernel installed for the binder worker thread before invoking
/// the handler.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn get_current_scheduler_policy() -> Result<i32> {
    // SAFETY: no pointer arguments; pid 0 (the calling thread) is always valid.
    let raw = unsafe { libc::sched_getscheduler(0) };
    if raw < 0 {
        return Err(last_os_error_status());
    }
    Ok(raw)
}

/// `errno` as a status; `0` (unset) is `Unknown`: rustix's `from_raw_os_error(0)` panics.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn last_os_error_status() -> StatusCode {
    StatusCode::from(std::io::Error::last_os_error())
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub fn get_current_scheduler_policy() -> Result<i32> {
    Err(StatusCode::InvalidOperation)
}

/// Last transaction failure detail reported by the kernel binder driver
/// for the current thread, as returned by `BINDER_GET_EXTENDED_ERROR`
/// (in AOSP libbinder from Android 14; kernel support varies).
///
/// Stable Rust mirror of the kernel's `struct binder_extended_error`
/// (`include/uapi/linux/android/binder.h:302-306` in AOSP /
/// `external/kernel-headers/.../binder.h`). See [`get_extended_error`]
/// for retrieval semantics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ExtendedError {
    /// Debug id of the last transaction or reply this thread sent. The driver sets
    /// `(id, BR_OK, 0)` when a transaction starts and the failure detail
    /// when it fails; reading resets it to `(0, BR_OK, 0)`, so `command ==
    /// BR_OK` means no failure is recorded.
    pub id: u32,
    /// The BR_ return code that surfaced the failure
    /// (typically `BR_FAILED_REPLY`).
    pub command: u32,
    /// Negated errno or other driver-specific code (`0` when the driver
    /// has no additional detail).
    pub param: i32,
}

/// Retrieve the kernel-side detail of the most recent transaction
/// failure on the current thread.
///
/// AOSP has no public getter: the private `IPCThreadState::logExtendedError()`
/// ([IPCThreadState.cpp](https://cs.android.com/android/platform/superproject/main/+/main:frameworks/native/libs/binder/IPCThreadState.cpp))
/// reads and logs it after every failed `waitForResponse`, gated on the
/// driver feature file `extended_error`. libbinder and the bionic UAPI header
/// carry the ioctl from `android-14.0.0_r1`; kernel support on older devices
/// varies. A driver without it answers an unknown command with `EINVAL` (`binder_ioctl`'s
/// `default:` arm), surfaced here as
/// `Err(StatusCode::InvalidOperation)` so callers can fall back to the
/// bare `StatusCode::FailedTransaction` signal from a failed `transact`.
///
/// Typical use pairs with a preceding `transact` that returned
/// `Err(StatusCode::FailedTransaction)`:
///
/// ```ignore
/// match svc.do_something(...) {
///     Err(StatusCode::FailedTransaction) => {
///         if let Ok(ee) = rsbinder::get_extended_error() {
///             eprintln!("driver detail: cmd={:#x} param={}", ee.command, ee.param);
///         }
///     }
///     _ => {}
/// }
/// ```
///
/// **Opt-in**: rsbinder does *not* call this automatically from the
/// `BR_FAILED_REPLY` arm. A no-op for callers that never invoke it.
pub fn get_extended_error() -> Result<ExtendedError> {
    // Pure-RPC process: an error, as the other accessors do, instead of an `as_self` panic.
    if !ProcessState::is_initialized() {
        return Err(StatusCode::InvalidOperation);
    }
    let mut ee = binder::binder_extended_error {
        id: 0,
        command: 0,
        param: 0,
    };
    let driver = ProcessState::as_self().driver();
    crate::sys::binder::get_extended_error(driver.as_ref(), &mut ee).map_err(|errno| {
        if errno == rustix::io::Errno::INVAL || errno == rustix::io::Errno::NOTTY {
            // Unknown cmd: `binder_ioctl` says `EINVAL`; the supported ioctl fails only `EFAULT`.
            StatusCode::InvalidOperation
        } else {
            errno_status(errno)
        }
    })?;
    Ok(ExtendedError {
        id: ee.id,
        command: ee.command,
        param: ee.param,
    })
}

/// Whether [`clear_calling_identity`] has been invoked on the current
/// in-flight transaction without a matching [`restore_calling_identity`].
///
/// Mirrors AOSP `IPCThreadState::hasExplicitIdentity()`
/// (`IPCThreadState.cpp:571`). Reset to `false` on every new incoming
/// `BR_TRANSACTION`, matching AOSP's per-transaction lifecycle
/// (`IPCThreadState.cpp:1141`).
///
/// Returns `false` when not currently dispatching a transaction, and also
/// while an RPC transaction is being dispatched — [`clear_calling_identity`]
/// is a no-op there, and the kernel transaction that may sit underneath a
/// nested RPC dispatch belongs to an outer frame.
pub fn has_explicit_identity() -> bool {
    if rpc_calling().is_some() {
        return false;
    }
    kernel_transaction(|tr| tr.has_explicit_identity).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    //! Tests that touch `THREAD_STATE` are Linux + binderfs only: `THREAD_STATE.with(..)` runs
    //! `ThreadState::new`, which captures the global `ProcessState` driver, so they call
    //! `ProcessState::init_default` (opens `/dev/binderfs/binder`) and run under
    //! `serial(binder)`. They run in `.github/workflows/integration-test.yml`, except the
    //! `rpc`-gated ones (`nested_kernel_transaction_answers_for_the_kernel_caller`): that job
    //! builds with default features, so they run only by hand (`--features rpc`, binderfs).
    //!
    //! # Mutation gates
    //!
    //! - `rpc_calling_context_is_read_restored_and_failclosed` (Plan 2-16 Phase B/C): runs
    //!   without a kernel `ProcessState` (hermetic, also on macOS). The own-uid / `!handling` /
    //!   `None` answers outside the guard also prove the pure-RPC accessors do not panic while
    //!   `ProcessState` is uninitialized.
    //! - `test_drive_dead_binder_handshake_orchestration`: obituary → queue → flush; an obituary
    //!   error skips neither, a queue error skips flush, the obituary error outranks a flush one.
    //!   A `?` on the obituary error would leave `BC_DEAD_BINDER_DONE` unsent.
    //! - `test_process_pending_derefs_handles_reentrant_push_from_drop`: a `BINDER_DEREFS` borrow held
    //!   across `deref_native_kernel` panics on the second `borrow_mut()` when entry removal runs
    //!   an `Inner<T>::drop` whose destructor makes another `BR_RELEASE` / `BR_DECREFS` land
    //!   (outgoing IPC → `wait_for_response` → `talk_with_driver` → `execute_command`). The test
    //!   stands in for that by pushing a second id into `pending_weak_derefs` from a
    //!   drop-fired sentinel, with no kernel involved.
    //! - `nested_kernel_transaction_answers_for_the_kernel_caller`: the `BR_TRANSACTION` is fed
    //!   to `execute_command` itself, so deleting `RpcCallingGuard::suspend()` from the kernel
    //!   dispatch path fails the test. The forged transaction is `TF_ONE_WAY` (no `BC_REPLY`, no
    //!   driver round trip) with an empty buffer; `free_buffer` would queue a `BC_FREE_BUFFER`
    //!   for a pointer the driver does not own, so the thread is marked a looper for the call
    //!   (suppressing the flush) and those bytes are discarded afterwards.
    //! - `a_sid_copy_stops_at_a_page_it_cannot_read`: a `PROT_NONE` page stands in for one the
    //!   driver has not installed (`SIGSEGV` there, `SIGBUS` from `binder_vm_fault`). Copying the
    //!   sid with a load instead of `process_vm_readv` faults on it; the body runs in a child test
    //!   process (`in_child_process`), so the fault fails this test, not the whole binary.
    //!   `a_sid_copy_crosses_pages_and_keeps_to_its_bound` pins the bound and the SELinux gate.

    use super::*;

    /// A looper makes its connection again after one loss, leaves after two in a row.
    #[test]
    fn a_looper_retries_a_lost_connection_once_in_a_row() {
        let (ok, failed) = (Ok(()), Err(StatusCode::DeadObject));
        let mut losses = Losses::default();
        assert!(losses.retry(&failed, true));
        assert!(!losses.retry(&failed, true), "a second loss in a row");

        let mut losses = Losses::default();
        assert!(losses.retry(&failed, true));
        assert!(!losses.retry(&ok, false));
        assert!(
            losses.retry(&failed, true),
            "a turn that went through ended the row"
        );
        assert!(!losses.retry(&failed, false), "no connection was lost");
        assert!(!losses.retry(&failed, true));
    }

    /// Accessors read the RPC context, restore and nest with the guard, and fail closed.
    #[cfg(feature = "rpc")]
    #[test]
    fn rpc_calling_context_is_read_restored_and_failclosed() {
        use crate::rpc::transport::PeerIdentity;
        use std::sync::Arc;

        // Outside any transaction (pure-RPC, no ProcessState): this process, as in AOSP.
        assert_eq!(get_calling_uid(), own_uid());
        assert_eq!(get_calling_pid(), own_pid());
        assert!(!is_handling_transaction());
        assert!(get_calling_sid().is_none());
        assert!(calling_caller().is_none());
        assert!(calling_caps().is_none());

        let unix_caps = crate::TransportCaps::FD_PASSING
            | crate::TransportCaps::TRUSTED_UID
            | crate::TransportCaps::SAME_HOST;
        {
            let _g = RpcCallingGuard::install(
                Arc::new(PeerIdentity::Local { uid: 1234, pid: 42 }),
                unix_caps,
            );
            assert_eq!(get_calling_uid(), 1234);
            assert_eq!(get_calling_pid(), 42);
            assert!(is_handling_transaction());
            // RPC carries no SELinux context.
            assert!(get_calling_sid().is_none());
            assert_eq!(CallingContext::current().uid, 1234);
            assert_eq!(CallingContext::current().pid, 42);
            // `calling_caller` exposes the full RPC peer (Phase C).
            match calling_caller() {
                Some(Caller::Rpc(PeerIdentity::Local { uid, pid })) => {
                    assert_eq!((uid, pid), (1234, 42));
                }
                other => panic!("expected Caller::Rpc(Local), got {other:?}"),
            }
            // The caps of the dispatching session.
            assert_eq!(calling_caps(), Some(unix_caps));
            // No callback connection here, so a feature needing one is refused locally.
            assert_eq!(
                calling_caps()
                    .unwrap()
                    .require(crate::TransportCaps::CALLBACKS, "a callback"),
                Err(crate::StatusCode::InvalidOperation)
            );

            // Nested vsock callback: the fail-closed sentinel, then the outer identity again.
            {
                let _g2 = RpcCallingGuard::install(
                    Arc::new(PeerIdentity::Vsock { cid: 7 }),
                    crate::TransportCaps::NONE,
                );
                assert_eq!(get_calling_uid(), RPC_UNKNOWN_CALLING_UID);
                assert_ne!(get_calling_uid(), 0, "sentinel must never read as root");
                assert_eq!(get_calling_pid(), -1);
                // The full peer is still exposed for cid-based decisions.
                assert!(matches!(
                    calling_caller(),
                    Some(Caller::Rpc(PeerIdentity::Vsock { cid: 7 }))
                ));
                assert_eq!(calling_caps(), Some(crate::TransportCaps::NONE));
            }
            assert_eq!(
                get_calling_uid(),
                1234,
                "outer identity restored after nesting"
            );
            assert_eq!(
                calling_caps(),
                Some(unix_caps),
                "outer caps restored after nesting"
            );
        }

        // Fully restored.
        assert_eq!(get_calling_uid(), own_uid());
        assert!(!is_handling_transaction());
        assert!(calling_caller().is_none());
        assert!(calling_caps().is_none());
    }

    #[test]
    fn test_return_to_str() {
        assert_eq!(return_to_str(binder::BR_OK), "BR_OK");
        assert_eq!(return_to_str(binder::BR_TRANSACTION), "BR_TRANSACTION");
        assert_eq!(return_to_str(binder::BR_REPLY), "BR_REPLY");
        assert_eq!(return_to_str(binder::BR_ACQUIRE), "BR_ACQUIRE");
        assert_eq!(return_to_str(binder::BR_INCREFS), "BR_INCREFS");
        assert_eq!(
            return_to_str(binder::BR_ACQUIRE_RESULT),
            "BR_ACQUIRE_RESULT"
        );
        assert_eq!(return_to_str(binder::BR_DEAD_BINDER), "BR_DEAD_BINDER");
        assert_eq!(
            return_to_str(binder::BR_CLEAR_DEATH_NOTIFICATION_DONE),
            "BR_CLEAR_DEATH_NOTIFICATION_DONE"
        );
        assert_eq!(return_to_str(binder::BR_FAILED_REPLY), "BR_FAILED_REPLY");
        assert_eq!(return_to_str(binder::BR_DEAD_REPLY), "BR_DEAD_REPLY");
        assert_eq!(return_to_str(binder::BR_FINISHED), "BR_FINISHED");
        assert_eq!(return_to_str(binder::BR_SPAWN_LOOPER), "BR_SPAWN_LOOPER");
        assert_eq!(
            return_to_str(binder::BR_ATTEMPT_ACQUIRE),
            "BR_ATTEMPT_ACQUIRE"
        );
        assert_eq!(return_to_str(binder::BR_NOOP), "BR_NOOP");
        assert_eq!(return_to_str(binder::BR_SPAWN_LOOPER), "BR_SPAWN_LOOPER");
        assert_eq!(return_to_str(binder::BR_ERROR), "BR_ERROR");
        assert_eq!(return_to_str(binder::BR_DEAD_REPLY), "BR_DEAD_REPLY");
        assert_eq!(return_to_str(binder::BR_FAILED_REPLY), "BR_FAILED_REPLY");
        assert_eq!(return_to_str(binder::BR_FROZEN_REPLY), "BR_FROZEN_REPLY");
        assert_eq!(
            return_to_str(binder::BR_TRANSACTION_SEC_CTX),
            "BR_TRANSACTION_SEC_CTX"
        );
        assert_eq!(return_to_str(binder::BR_DECREFS), "BR_DECREFS");
        assert_eq!(
            return_to_str(binder::BR_TRANSACTION_COMPLETE),
            "BR_TRANSACTION_COMPLETE"
        );
        assert_eq!(
            return_to_str(binder::BR_ONEWAY_SPAM_SUSPECT),
            "BR_ONEWAY_SPAM_SUSPECT"
        );
        // Freeze-observer BR strings.
        assert_eq!(
            return_to_str(binder::BR_TRANSACTION_PENDING_FROZEN),
            "BR_TRANSACTION_PENDING_FROZEN"
        );
        assert_eq!(return_to_str(binder::BR_FROZEN_BINDER), "BR_FROZEN_BINDER");
        assert_eq!(
            return_to_str(binder::BR_CLEAR_FREEZE_NOTIFICATION_DONE),
            "BR_CLEAR_FREEZE_NOTIFICATION_DONE"
        );
    }

    /// `_IO('r', 20)`, `_IOR('r', 21, binder_frozen_state_info)`, `_IOR('r', 22, uintptr)`.
    #[test]
    fn freeze_observer_br_constants_match_uapi() {
        // _IO('r', 20)
        assert_eq!(binder::BR_TRANSACTION_PENDING_FROZEN, 29204);
        // _IOR('r', 21, binder_frozen_state_info) — sizeof=16
        assert_eq!(binder::BR_FROZEN_BINDER, 2148561429);
        // _IOR('r', 22, binder_uintptr_t) — sizeof=8
        assert_eq!(binder::BR_CLEAR_FREEZE_NOTIFICATION_DONE, 2148037142);
    }

    /// `_IOW('c', 19 and 20, binder_handle_cookie)`, `_IOW('c', 21, binder_uintptr_t)`.
    #[test]
    fn freeze_observer_bc_constants_match_uapi() {
        // _IOW('c', 19, binder_handle_cookie) — sizeof packed = 12
        assert_eq!(binder::BC_REQUEST_FREEZE_NOTIFICATION, 1074553619);
        // _IOW('c', 20, binder_handle_cookie) — sizeof = 12
        assert_eq!(binder::BC_CLEAR_FREEZE_NOTIFICATION, 1074553620);
        // _IOW('c', 21, binder_uintptr_t) — sizeof = 8
        assert_eq!(binder::BC_FREEZE_NOTIFICATION_DONE, 1074291477);
    }

    /// u64 cookie + u32 is_frozen + u32 reserved = 16 bytes, aligned as `u64` (4 on i686, as in C).
    #[test]
    fn binder_frozen_state_info_layout() {
        use crate::sys::binder_frozen_state_info;
        assert_eq!(std::mem::size_of::<binder_frozen_state_info>(), 16);
        assert_eq!(
            std::mem::align_of::<binder_frozen_state_info>(),
            std::mem::align_of::<u64>()
        );
    }

    #[test]
    fn test_command_to_str() {
        assert_eq!(command_to_str(binder::BC_TRANSACTION), "BC_TRANSACTION");
        assert_eq!(command_to_str(binder::BC_REPLY), "BC_REPLY");
        assert_eq!(
            command_to_str(binder::BC_ACQUIRE_RESULT),
            "BC_ACQUIRE_RESULT"
        );
        assert_eq!(command_to_str(binder::BC_FREE_BUFFER), "BC_FREE_BUFFER");
        assert_eq!(command_to_str(binder::BC_INCREFS), "BC_INCREFS");
        assert_eq!(command_to_str(binder::BC_ACQUIRE), "BC_ACQUIRE");
        assert_eq!(command_to_str(binder::BC_RELEASE), "BC_RELEASE");
        assert_eq!(command_to_str(binder::BC_DECREFS), "BC_DECREFS");
        assert_eq!(command_to_str(binder::BC_INCREFS_DONE), "BC_INCREFS_DONE");
        assert_eq!(command_to_str(binder::BC_ACQUIRE_DONE), "BC_ACQUIRE_DONE");
        assert_eq!(
            command_to_str(binder::BC_ATTEMPT_ACQUIRE),
            "BC_ATTEMPT_ACQUIRE"
        );
        assert_eq!(
            command_to_str(binder::BC_REGISTER_LOOPER),
            "BC_REGISTER_LOOPER"
        );
        assert_eq!(command_to_str(binder::BC_ENTER_LOOPER), "BC_ENTER_LOOPER");
        assert_eq!(command_to_str(binder::BC_EXIT_LOOPER), "BC_EXIT_LOOPER");
        assert_eq!(
            command_to_str(binder::BC_REQUEST_DEATH_NOTIFICATION),
            "BC_REQUEST_DEATH_NOTIFICATION"
        );
        assert_eq!(
            command_to_str(binder::BC_CLEAR_DEATH_NOTIFICATION),
            "BC_CLEAR_DEATH_NOTIFICATION"
        );
        assert_eq!(
            command_to_str(binder::BC_DEAD_BINDER_DONE),
            "BC_DEAD_BINDER_DONE"
        );
        assert_eq!(
            command_to_str(binder::BC_TRANSACTION_SG),
            "BC_TRANSACTION_SG"
        );
        assert_eq!(command_to_str(binder::BC_REPLY_SG), "BC_REPLY_SG");
        // Freeze-observer BC strings.
        assert_eq!(
            command_to_str(binder::BC_REQUEST_FREEZE_NOTIFICATION),
            "BC_REQUEST_FREEZE_NOTIFICATION"
        );
        assert_eq!(
            command_to_str(binder::BC_CLEAR_FREEZE_NOTIFICATION),
            "BC_CLEAR_FREEZE_NOTIFICATION"
        );
        assert_eq!(
            command_to_str(binder::BC_FREEZE_NOTIFICATION_DONE),
            "BC_FREEZE_NOTIFICATION_DONE"
        );
    }

    struct KernelTarget;
    impl Remotable for KernelTarget {
        fn descriptor() -> &'static str {
            "x.y.INamed"
        }
        fn on_transact(&self, _: TransactionCode, _: &mut Parcel, _: &mut Parcel) -> Result<()> {
            Ok(())
        }
        fn on_dump(&self, _: &mut dyn std::io::Write, _: &[String]) -> Result<()> {
            Ok(())
        }
    }

    /// The kernel dispatch of `t` for code 1; the binder supplies only the observer's descriptor.
    fn dispatch_kernel(t: &dyn Transactable, reply: &mut Parcel) -> Result<()> {
        let binder = Interface::as_binder(&crate::native::Binder::new(KernelTarget));
        let mut tr = TransactionData::default();
        tr.code = 1;
        dispatch_kernel_observed(&binder, t, &tr, &mut Parcel::new(), reply)
    }

    /// A panic becomes `Err(Unknown)` with the partial reply reset (`binder::run_handler`).
    #[test]
    fn a_kernel_handler_panic_is_unknown_and_discards_the_reply() {
        struct PanickingTransactable;
        impl Transactable for PanickingTransactable {
            fn transact(
                &self,
                _code: TransactionCode,
                _reader: &mut Parcel,
                reply: &mut Parcel,
            ) -> Result<()> {
                // Partial write then panic: the test checks the partial reply is discarded.
                reply.write::<i32>(&0x6EAD_BEEFi32).ok();
                panic!("simulated transactable panic");
            }
        }

        let mut reply = Parcel::new();
        let result = dispatch_kernel(&PanickingTransactable, &mut reply);

        assert!(
            matches!(result, Err(StatusCode::Unknown)),
            "expected Err(StatusCode::Unknown), got {result:?}"
        );
        assert_eq!(
            reply.data_size(),
            0,
            "partial reply must be discarded after a panic so the \
             client does not misparse half-formed data"
        );
    }

    /// A non-panicking `transact`'s `Result` passes through the panic guard unchanged.
    #[test]
    fn a_kernel_handler_result_passes_the_panic_guard() {
        struct OkTransactable;
        impl Transactable for OkTransactable {
            fn transact(
                &self,
                _code: TransactionCode,
                _reader: &mut Parcel,
                reply: &mut Parcel,
            ) -> Result<()> {
                reply.write::<i32>(&42i32)?;
                Ok(())
            }
        }

        struct ErrTransactable;
        impl Transactable for ErrTransactable {
            fn transact(
                &self,
                _code: TransactionCode,
                _reader: &mut Parcel,
                _reply: &mut Parcel,
            ) -> Result<()> {
                Err(StatusCode::PermissionDenied)
            }
        }

        let mut reply = Parcel::new();
        assert!(dispatch_kernel(&OkTransactable, &mut reply).is_ok());
        assert_eq!(reply.data_size(), std::mem::size_of::<i32>());

        let mut reply = Parcel::new();
        let err = dispatch_kernel(&ErrTransactable, &mut reply);
        assert!(matches!(err, Err(StatusCode::PermissionDenied)));
    }

    /// A handler's `DeadObject` is replied as `FailedTransaction`, others as they are.
    #[test]
    fn a_handler_dead_object_is_not_replied_as_dead_object() {
        struct Fails(StatusCode);
        impl Transactable for Fails {
            fn transact(&self, _: TransactionCode, _: &mut Parcel, _: &mut Parcel) -> Result<()> {
                Err(self.0)
            }
        }
        let replied = |status| dispatch_kernel(&Fails(status), &mut Parcel::new());
        assert_eq!(
            replied(StatusCode::DeadObject),
            Err(StatusCode::FailedTransaction)
        );
        assert_eq!(
            replied(StatusCode::PermissionDenied),
            Err(StatusCode::PermissionDenied)
        );
    }

    /// Phase order, no short-circuit and error priority; see `# Mutation gates`.
    #[test]
    fn test_drive_dead_binder_handshake_orchestration() {
        use std::cell::RefCell;

        let order = RefCell::new(Vec::<&'static str>::new());
        let push = |label: &'static str| order.borrow_mut().push(label);

        // Case A: all phases succeed.
        let result = drive_dead_binder_handshake(
            42,
            || {
                push("obituary");
                Ok(())
            },
            || {
                push("queue");
                Ok(())
            },
            || {
                push("flush");
                Ok(())
            },
        );
        assert!(result.is_ok());
        assert_eq!(*order.borrow(), vec!["obituary", "queue", "flush"]);
        order.borrow_mut().clear();

        // Case B: obituary errors → queue and flush still run, so BC_DEAD_BINDER_DONE goes out.
        let result = drive_dead_binder_handshake(
            42,
            || {
                push("obituary");
                Err(StatusCode::DeadObject)
            },
            || {
                push("queue");
                Ok(())
            },
            || {
                push("flush");
                Ok(())
            },
        );
        assert!(matches!(result, Err(StatusCode::DeadObject)));
        assert_eq!(*order.borrow(), vec!["obituary", "queue", "flush"]);
        order.borrow_mut().clear();

        // Case C: queue write fails → flush skipped (documented edge); queue error surfaces.
        let result = drive_dead_binder_handshake(
            42,
            || {
                push("obituary");
                Ok(())
            },
            || {
                push("queue");
                Err(StatusCode::NoMemory)
            },
            || {
                push("flush");
                Ok(())
            },
        );
        assert!(matches!(result, Err(StatusCode::NoMemory)));
        assert_eq!(*order.borrow(), vec!["obituary", "queue"]);
        order.borrow_mut().clear();

        // Case D: obituary OK, flush errors → flush error surfaces.
        let result = drive_dead_binder_handshake(
            42,
            || {
                push("obituary");
                Ok(())
            },
            || {
                push("queue");
                Ok(())
            },
            || {
                push("flush");
                Err(StatusCode::DeadObject)
            },
        );
        assert!(matches!(result, Err(StatusCode::DeadObject)));
        assert_eq!(*order.borrow(), vec!["obituary", "queue", "flush"]);
        order.borrow_mut().clear();

        // Case E: obituary and flush both fail → obituary error surfaces; flush error only logged.
        let result = drive_dead_binder_handshake(
            42,
            || {
                push("obituary");
                Err(StatusCode::PermissionDenied)
            },
            || {
                push("queue");
                Ok(())
            },
            || {
                push("flush");
                Err(StatusCode::DeadObject)
            },
        );
        assert!(
            matches!(result, Err(StatusCode::PermissionDenied)),
            "obituary error must take priority over flush error, got {result:?}"
        );
        assert_eq!(*order.borrow(), vec!["obituary", "queue", "flush"]);
        order.borrow_mut().clear();

        // Case F: obituary panics → the done is still queued, no flush, `Unknown`.
        let result = drive_dead_binder_handshake(
            42,
            || {
                push("obituary");
                panic!("a recipient's drop panics");
            },
            || {
                push("queue");
                Ok(())
            },
            || {
                push("flush");
                Ok(())
            },
        );
        assert_eq!(result, Err(StatusCode::Unknown));
        assert_eq!(*order.borrow(), vec!["obituary", "queue"]);
    }

    /// The done is queued exactly once after the notification, even when it panics.
    #[test]
    fn frozen_binder_handshake_queues_the_done_once_whatever_notify_does() {
        use std::cell::RefCell;

        let order = RefCell::new(Vec::<&'static str>::new());
        let push = |label: &'static str| order.borrow_mut().push(label);

        let result = drive_frozen_binder_handshake(
            7,
            || push("notify"),
            || {
                push("queue");
                Ok(())
            },
        );
        assert!(result.is_ok());
        assert_eq!(*order.borrow(), vec!["notify", "queue"]);
        order.borrow_mut().clear();

        let result = drive_frozen_binder_handshake(
            7,
            || {
                push("notify");
                panic!("rsbinder bug inside the notification");
            },
            || {
                push("queue");
                Ok(())
            },
        );
        assert!(result.is_ok());
        assert_eq!(*order.borrow(), vec!["notify", "queue"]);
        order.borrow_mut().clear();

        // Only a failed write (an unhealthy `out_parcel`) surfaces.
        let result =
            drive_frozen_binder_handshake(7, || push("notify"), || Err(StatusCode::NoMemory));
        assert_eq!(result, Err(StatusCode::NoMemory));
        assert_eq!(*order.borrow(), vec!["notify"]);
    }

    /// A re-entrant push from a user `Inner<T>::drop` mid-drain; see `# Mutation gates`.
    #[test]
    #[cfg_attr(
        not(any(target_os = "linux", target_os = "android")),
        ignore = "requires /dev/binder"
    )]
    #[serial_test::serial(binder)]
    fn test_process_pending_derefs_handles_reentrant_push_from_drop() {
        use std::sync::atomic::AtomicU64;
        use std::sync::{self, Mutex};
        let process = ProcessState::init_default().expect("init_default");

        let drop_log: Arc<Mutex<Vec<u64>>> = Arc::new(Mutex::new(Vec::new()));
        let pusher_target: Arc<AtomicU64> = Arc::new(AtomicU64::new(0));

        // Sentinel B: drop pushes nothing, only records that it fired.
        struct DropFireSentinel {
            my_id: Arc<AtomicU64>,
            log: Arc<Mutex<Vec<u64>>>,
        }
        impl Drop for DropFireSentinel {
            fn drop(&mut self) {
                self.log
                    .lock()
                    .unwrap()
                    .push(self.my_id.load(Ordering::SeqCst));
            }
        }
        impl IBinder for DropFireSentinel {
            fn link_to_death(&self, _: sync::Weak<dyn DeathRecipient>) -> Result<()> {
                Err(StatusCode::InvalidOperation)
            }
            fn unlink_to_death(&self, _: sync::Weak<dyn DeathRecipient>) -> Result<()> {
                Err(StatusCode::InvalidOperation)
            }
            fn ping_binder(&self) -> Result<()> {
                Ok(())
            }
            fn as_any(&self) -> &dyn std::any::Any {
                self
            }
            fn as_transactable(&self) -> Option<&dyn Transactable> {
                None
            }
            fn descriptor(&self) -> &str {
                "rsbinder.test.DropFireSentinel"
            }
            fn is_remote(&self) -> bool {
                false
            }
        }

        // Sentinel A: its drop pushes B's id into BINDER_DEREFS, like a mid-drain BR_DECREFS.
        struct ReentrantPusher {
            my_id: Arc<AtomicU64>,
            target: Arc<AtomicU64>,
            log: Arc<Mutex<Vec<u64>>>,
        }
        impl Drop for ReentrantPusher {
            fn drop(&mut self) {
                self.log
                    .lock()
                    .unwrap()
                    .push(self.my_id.load(Ordering::SeqCst));
                let target_id = self.target.load(Ordering::SeqCst);
                if target_id != 0 {
                    BINDER_DEREFS.with(|d| {
                        d.borrow_mut().pending_weak_derefs.push_back(target_id);
                    });
                }
            }
        }
        impl IBinder for ReentrantPusher {
            fn link_to_death(&self, _: sync::Weak<dyn DeathRecipient>) -> Result<()> {
                Err(StatusCode::InvalidOperation)
            }
            fn unlink_to_death(&self, _: sync::Weak<dyn DeathRecipient>) -> Result<()> {
                Err(StatusCode::InvalidOperation)
            }
            fn ping_binder(&self) -> Result<()> {
                Ok(())
            }
            fn as_any(&self) -> &dyn std::any::Any {
                self
            }
            fn as_transactable(&self) -> Option<&dyn Transactable> {
                None
            }
            fn descriptor(&self) -> &str {
                "rsbinder.test.ReentrantPusher"
            }
            fn is_remote(&self) -> bool {
                false
            }
        }

        // Publish B first so we know its id before constructing A.
        let id_b_holder = Arc::new(AtomicU64::new(0));
        let arc_b: Arc<dyn IBinder> = Arc::new(DropFireSentinel {
            my_id: Arc::clone(&id_b_holder),
            log: Arc::clone(&drop_log),
        });
        let id_b = process.publish_native(Arc::clone(&arc_b));
        id_b_holder.store(id_b, Ordering::SeqCst);
        // kernel_refs 1 so the deref removes the entry; binder_pin stays the only holder.
        process
            .ref_native_kernel(id_b)
            .expect("ref_native_kernel(id_b)");
        // Drop user-side clone: the table holds the only strong now.
        drop(arc_b);

        // Configure pusher target to id_b before publishing A.
        pusher_target.store(id_b, Ordering::SeqCst);

        let id_a_holder = Arc::new(AtomicU64::new(0));
        let arc_a: Arc<dyn IBinder> = Arc::new(ReentrantPusher {
            my_id: Arc::clone(&id_a_holder),
            target: Arc::clone(&pusher_target),
            log: Arc::clone(&drop_log),
        });
        let id_a = process.publish_native(Arc::clone(&arc_a));
        id_a_holder.store(id_a, Ordering::SeqCst);
        process
            .ref_native_kernel(id_a)
            .expect("ref_native_kernel(id_a)");
        drop(arc_a);

        // Push only id_a as a strong deref: A's drop pushes id_b during the drain.
        BINDER_DEREFS.with(|d| {
            d.borrow_mut().pending_strong_derefs.push_back(id_a);
        });

        // A's drop re-borrows BINDER_DEREFS mid-drain; a borrow held across it would panic.
        process_pending_derefs().expect("process_pending_derefs must not panic or error");

        // Both natives dropped: the outer loop picked up the re-entrant push.
        let log = drop_log.lock().unwrap();
        assert_eq!(
            log.len(),
            2,
            "both A and B must have dropped exactly once, got {log:?}"
        );
        assert!(log.contains(&id_a), "A's drop must fire, got {log:?}");
        assert!(log.contains(&id_b), "B's drop must fire, got {log:?}");

        // Both queues must be empty after drain.
        BINDER_DEREFS.with(|d| {
            let derefs = d.borrow();
            assert!(
                derefs.pending_weak_derefs.is_empty(),
                "weak queue must be empty after drain"
            );
            assert!(
                derefs.pending_strong_derefs.is_empty(),
                "strong queue must be empty after drain"
            );
        });

        // Both entries must be removed from the published_natives table.
        assert!(process.lookup_native(id_a).is_none());
        assert!(process.lookup_native(id_b).is_none());
    }

    // ---- calling-identity + strict-mode API: synthetic `TransactionState`, no driver ----

    /// Installs a fake in-flight transaction; drop restores the previous one (usually `None`).
    #[cfg(target_os = "linux")]
    struct FakeTransactionGuard {
        previous: Option<TransactionState>,
    }

    #[cfg(target_os = "linux")]
    impl FakeTransactionGuard {
        fn install(
            calling_uid: binder::uid_t,
            calling_pid: binder::pid_t,
            calling_sid: Option<CString>,
        ) -> Self {
            let new_state = TransactionState {
                calling_pid,
                calling_sid,
                calling_uid,
                last_transaction_binder_flags: 0,
                has_explicit_identity: false,
            };
            let previous = THREAD_STATE.with(|ts| ts.borrow_mut().transaction.replace(new_state));
            FakeTransactionGuard { previous }
        }
    }

    #[cfg(target_os = "linux")]
    impl Drop for FakeTransactionGuard {
        fn drop(&mut self) {
            THREAD_STATE.with(|ts| {
                ts.borrow_mut().transaction = self.previous.take();
            });
        }
    }

    /// Outside a transaction: own uid/pid, no SID, clear token 0, restore a no-op.
    #[test]
    #[cfg(target_os = "linux")]
    #[serial_test::serial(binder)]
    fn test_get_calling_outside_transaction_returns_defaults() {
        ProcessState::init_default().expect("init_default");
        // Clear a prior test's `THREAD_STATE.transaction`: `serial(binder)` keeps thread-locals.
        let _ = THREAD_STATE.with(|ts| ts.borrow_mut().transaction.take());
        assert!(!is_handling_transaction());
        // AOSP `IPCThreadState::getCallingUid/Pid`: this process, never root.
        assert_eq!(get_calling_uid(), own_uid());
        assert_eq!(get_calling_pid(), own_pid());
        assert!(get_calling_sid().is_none());
        assert!(!has_explicit_identity());
        // clear/restore are no-ops outside a transaction; the token names this process (AOSP).
        let token = clear_calling_identity();
        assert_eq!(unpack_calling_uid(token), own_uid());
        assert_eq!(unpack_calling_pid(token), own_pid());
        assert!(!unpack_has_explicit_identity(token));
        restore_calling_identity(0xDEAD_BEEF_DEAD_BEEFu64 as i64); // must not panic
        assert_eq!(get_calling_uid(), own_uid());

        // Restored inside a transaction, it makes this process the caller, never uid 0.
        let _guard = FakeTransactionGuard::install(1000, 9999, None);
        restore_calling_identity(token);
        assert_eq!(get_calling_uid(), own_uid());
        assert_eq!(get_calling_pid(), own_pid());
    }

    /// Getters return the kernel-delivered values; the SID is a `CString` copy of secctx.
    #[test]
    #[cfg(target_os = "linux")]
    #[serial_test::serial(binder)]
    fn test_get_calling_inside_transaction_extracts_fields() {
        ProcessState::init_default().expect("init_default");
        let sid_cstring = std::ffi::CString::new("u:r:system_server:s0").unwrap();
        let _guard = FakeTransactionGuard::install(1000, 9999, Some(sid_cstring));

        assert!(is_handling_transaction());
        assert_eq!(get_calling_uid(), 1000);
        assert_eq!(get_calling_pid(), 9999);

        let sid = get_calling_sid().expect("SID present when secctx pointer non-null");
        assert_eq!(sid.to_str().unwrap(), "u:r:system_server:s0");

        // Each call returns a fresh CString; the transaction state keeps its own copy.
        let sid2 = get_calling_sid().expect("second call also returns Some");
        assert_eq!(sid, sid2);
        assert!(!std::ptr::eq(sid.as_ptr(), sid2.as_ptr()));
    }

    /// Records the calling-identity answers inside the dispatch, read after `execute_command`.
    #[cfg(all(target_os = "linux", feature = "rpc"))]
    #[derive(Default)]
    struct RecordingNative {
        observed: std::sync::Mutex<Option<(Option<crate::TransportCaps>, Option<Caller>)>>,
    }

    #[cfg(all(target_os = "linux", feature = "rpc"))]
    impl Transactable for RecordingNative {
        fn transact(&self, _: TransactionCode, _: &mut Parcel, _: &mut Parcel) -> Result<()> {
            *self.observed.lock().unwrap() = Some((calling_caps(), calling_caller()));
            Ok(())
        }
    }

    #[cfg(all(target_os = "linux", feature = "rpc"))]
    impl IBinder for RecordingNative {
        fn link_to_death(&self, _: std::sync::Weak<dyn DeathRecipient>) -> Result<()> {
            Err(StatusCode::InvalidOperation)
        }
        fn unlink_to_death(&self, _: std::sync::Weak<dyn DeathRecipient>) -> Result<()> {
            Err(StatusCode::InvalidOperation)
        }
        fn ping_binder(&self) -> Result<()> {
            Ok(())
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
        fn as_transactable(&self) -> Option<&dyn Transactable> {
            Some(self)
        }
        fn descriptor(&self) -> &str {
            "rsbinder.test.RecordingNative"
        }
        fn is_remote(&self) -> bool {
            false
        }
    }

    /// A kernel call nested in an RPC handler sees the kernel caller; see `# Mutation gates`.
    #[test]
    #[cfg(all(target_os = "linux", feature = "rpc"))]
    #[serial_test::serial(binder)]
    fn nested_kernel_transaction_answers_for_the_kernel_caller() {
        use crate::rpc::transport::PeerIdentity;
        use std::sync::Arc;

        ProcessState::init_default().expect("init_default");
        let _ = THREAD_STATE.with(|ts| ts.borrow_mut().transaction.take());

        let recorder = Arc::new(RecordingNative::default());
        let id = ProcessState::as_self().publish_native(recorder.clone());

        let unix_caps = crate::TransportCaps::FD_PASSING
            | crate::TransportCaps::TRUSTED_UID
            | crate::TransportCaps::SAME_HOST;
        // An RPC handler's outgoing kernel call delivers the kernel transaction below into it.
        let _rpc = RpcCallingGuard::install(
            Arc::new(PeerIdentity::Local { uid: 1234, pid: 42 }),
            unix_caps,
        );
        assert_eq!(calling_caps(), Some(unix_caps));

        let mut buffer = [0u8; 8];
        let mut offsets = [0 as binder_size_t; 1];
        let mut tr = TransactionData::default();
        tr.set_target_ptr(id);
        tr.code = 1;
        tr.flags = binder::TF_ONE_WAY;
        tr.sender_pid = 9999;
        tr.sender_euid = 1000;
        tr.buffer = buffer.as_mut_ptr() as _;
        tr.offsets = offsets.as_mut_ptr() as _;

        let (was_looper, mark) = THREAD_STATE.with(|ts| {
            let mut ts = ts.borrow_mut();
            let was_looper = ts.is_looper;
            ts.is_looper = true;
            let mark = ts.unflushed_mark();
            ts.in_parcel.set_data_size(0).expect("reset in_parcel");
            ts.in_parcel.set_data_position(0);
            ts.in_parcel
                .write_transaction(&tr)
                .expect("forge BR_TRANSACTION payload");
            ts.in_parcel.set_data_position(0);
            (was_looper, mark)
        });

        let dispatched = execute_command(binder::BR_TRANSACTION as i32);

        THREAD_STATE.with(|ts| {
            discard_unflushed_commands(ts, mark, false);
            let mut ts = ts.borrow_mut();
            ts.is_looper = was_looper;
            let _ = ts.in_parcel.set_data_size(0);
        });
        dispatched.expect("execute_command");

        let (caps, caller) = recorder
            .observed
            .lock()
            .unwrap()
            .take()
            .expect("the handler ran");
        assert_eq!(caps, Some(crate::TransportCaps::KERNEL));
        assert!(matches!(
            caller,
            Some(Caller::Kernel {
                uid: 1000,
                pid: 9999,
                ..
            })
        ));

        // The RPC handler resumes where it left off.
        assert_eq!(calling_caps(), Some(unix_caps));
        assert_eq!(get_calling_uid(), 1234);
    }

    /// A native whose handler sets a policy and drops its own table entry, and whose drop panics.
    #[cfg(target_os = "linux")]
    struct UnpublishingNative {
        id: std::sync::OnceLock<u64>,
    }

    #[cfg(target_os = "linux")]
    impl Transactable for UnpublishingNative {
        fn transact(&self, _: TransactionCode, _: &mut Parcel, _: &mut Parcel) -> Result<()> {
            set_strict_mode_policy(0x55);
            let id = *self.id.get().expect("published");
            let ps = ProcessState::as_self();
            assert!(ps.ref_native_kernel(id).is_some());
            assert!(ps.deref_native_kernel(id).is_some());
            assert!(ps.lookup_native(id).is_none(), "the entry is gone");
            Ok(())
        }
    }

    #[cfg(target_os = "linux")]
    impl IBinder for UnpublishingNative {
        fn link_to_death(&self, _: std::sync::Weak<dyn DeathRecipient>) -> Result<()> {
            Err(StatusCode::InvalidOperation)
        }
        fn unlink_to_death(&self, _: std::sync::Weak<dyn DeathRecipient>) -> Result<()> {
            Err(StatusCode::InvalidOperation)
        }
        fn ping_binder(&self) -> Result<()> {
            Ok(())
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
        fn as_transactable(&self) -> Option<&dyn Transactable> {
            Some(self)
        }
        fn descriptor(&self) -> &str {
            "rsbinder.test.UnpublishingNative"
        }
        fn is_remote(&self) -> bool {
            false
        }
    }

    #[cfg(target_os = "linux")]
    impl Drop for UnpublishingNative {
        fn drop(&mut self) {
            panic!("UnpublishingNative dropped");
        }
    }

    /// Plan 18 D6: a panic in the arm's last drop of an unpublished native restores the frame.
    #[test]
    #[cfg(target_os = "linux")]
    #[serial_test::serial(binder)]
    fn a_panic_after_the_dispatch_restores_the_transaction_frame() {
        ProcessState::init_default().expect("init_default");
        let _ = THREAD_STATE.with(|ts| ts.borrow_mut().transaction.take());
        set_strict_mode_policy(0x11);

        let native = Arc::new(UnpublishingNative {
            id: std::sync::OnceLock::new(),
        });
        let id = ProcessState::as_self().publish_native(native.clone());
        native.id.set(id).expect("once");
        // The table entry, then the arm's `strong`, are the last references.
        drop(native);

        let mut buffer = [0u8; 8];
        let mut offsets = [0 as binder_size_t; 1];
        let mut tr = TransactionData::default();
        tr.set_target_ptr(id);
        tr.code = 1;
        tr.flags = binder::TF_ONE_WAY;
        tr.sender_pid = 9999;
        tr.sender_euid = 1000;
        tr.buffer = buffer.as_mut_ptr() as _;
        tr.offsets = offsets.as_mut_ptr() as _;

        let (was_looper, mark) = THREAD_STATE.with(|ts| {
            let mut ts = ts.borrow_mut();
            let was_looper = ts.is_looper;
            ts.is_looper = true;
            let mark = ts.unflushed_mark();
            ts.in_parcel.set_data_size(0).expect("reset in_parcel");
            ts.in_parcel.set_data_position(0);
            ts.in_parcel
                .write_transaction(&tr)
                .expect("forge BR_TRANSACTION payload");
            ts.in_parcel.set_data_position(0);
            (was_looper, mark)
        });

        let unwound = std::panic::catch_unwind(|| execute_command(binder::BR_TRANSACTION as i32));

        let (transaction, policy) = THREAD_STATE.with(|ts| {
            discard_unflushed_commands(ts, mark, false);
            let mut ts = ts.borrow_mut();
            ts.is_looper = was_looper;
            let _ = ts.in_parcel.set_data_size(0);
            (ts.transaction.take().is_some(), ts.strict_mode_policy)
        });
        set_strict_mode_policy(0);
        assert!(
            unwound.is_err(),
            "the native's drop panicked through the arm"
        );
        assert!(!transaction, "the transaction frame was restored");
        assert_eq!(policy, 0x11, "the caller's policy was restored");
    }

    /// Plain `BR_TRANSACTION` (not `_SEC_CTX`): no SID even while handling a transaction.
    #[test]
    #[cfg(target_os = "linux")]
    #[serial_test::serial(binder)]
    fn test_get_calling_sid_null_secctx_returns_none() {
        ProcessState::init_default().expect("init_default");
        let _guard = FakeTransactionGuard::install(1000, 9999, None);
        assert!(is_handling_transaction());
        assert_eq!(get_calling_uid(), 1000);
        assert!(get_calling_sid().is_none());
    }

    /// A handler may free the transaction buffer first (`mem::take(reader)`); the sid survives it.
    #[test]
    #[cfg(target_os = "linux")]
    #[serial_test::serial(binder)]
    fn calling_sid_outlives_the_transaction_buffer() {
        ProcessState::init_default().expect("init_default");
        let mut buffer = b"u:r:system_server:s0\0".to_vec();
        let mut data = TransactionData::default();
        data.sender_euid = 1000;
        let start = buffer.as_ptr() as usize;
        let sid = copy_c_string(start, start + buffer.len());
        let state = TransactionState::from_transaction_data(&data, sid);
        buffer.fill(b'X');
        drop(buffer);
        let previous = THREAD_STATE.with(|ts| ts.borrow_mut().transaction.replace(state));

        let sid = get_calling_sid();
        let caller = calling_caller();
        let context = CallingContext::current();
        THREAD_STATE.with(|ts| ts.borrow_mut().transaction = previous);

        let expected = CString::new("u:r:system_server:s0").unwrap();
        assert_eq!(sid.as_ref(), Some(&expected));
        match caller {
            Some(Caller::Kernel { uid, sid, .. }) => {
                assert_eq!((uid, sid.as_ref()), (1000, Some(&expected)));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(context.sid.as_ref(), Some(&expected));
    }

    /// Anonymous pages laid out as a receive mapping; `PROT_NONE` ones model uninstalled pages.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    struct Pages {
        ptr: *mut std::ffi::c_void,
        len: usize,
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    impl Pages {
        /// `count` pages holding `writes` (offset, bytes); the pages in `none` become `PROT_NONE`.
        fn new(count: usize, writes: &[(usize, &[u8])], none: &[usize]) -> Self {
            use rustix::mm::{MapFlags, MprotectFlags, ProtFlags};
            let page = rustix::param::page_size();
            let len = count * page;
            let prot = ProtFlags::READ | ProtFlags::WRITE;
            // SAFETY: a new private anonymous mapping, at an address the kernel picks.
            let ptr = unsafe {
                rustix::mm::mmap_anonymous(std::ptr::null_mut(), len, prot, MapFlags::PRIVATE)
            }
            .unwrap();
            // SAFETY: the read-write mapping just created; nothing else refers to it meanwhile.
            let bytes = unsafe { std::slice::from_raw_parts_mut(ptr.cast::<u8>(), len) };
            for &(at, data) in writes {
                bytes[at..at + data.len()].copy_from_slice(data);
            }
            for &i in none {
                assert!(i < count);
                // SAFETY: page `i` lies in the mapping, and no reference into it is live.
                unsafe {
                    rustix::mm::mprotect(ptr.byte_add(i * page), page, MprotectFlags::empty())
                }
                .unwrap();
            }
            Pages { ptr, len }
        }

        fn range(&self) -> std::ops::Range<usize> {
            self.ptr as usize..self.ptr as usize + self.len
        }
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    impl Drop for Pages {
        fn drop(&mut self) {
            // SAFETY: the mapping `new` created, unmapped once; no reference into it remains.
            unsafe { rustix::mm::munmap(self.ptr, self.len) }.unwrap();
        }
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    use crate::tests::in_child_process;

    /// A refused freeze request behind queued commands fails instead of aborting.
    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[serial_test::serial(binder)]
    fn a_refused_freeze_request_behind_queued_commands_fails() {
        in_child_process(
            "thread_state::tests::a_refused_freeze_request_behind_queued_commands_fails",
            || {
                // No such ref: refused by both drivers, and by one without freeze notifications.
                const NO_REF: u32 = 0x7fff_fff0;
                ProcessState::init_default().expect("init_default");
                THREAD_STATE.with(|ts| {
                    // Applied by the driver and cancelling out: a weak ref on the context manager.
                    let mut ts = ts.borrow_mut();
                    for cmd in [binder::BC_INCREFS, binder::BC_DECREFS] {
                        ts.out_parcel.write_cmd::<u32>(&cmd).unwrap();
                        ts.out_parcel.write_cmd::<u32>(&0).unwrap();
                    }
                });
                assert!(send_freeze_request(NO_REF).is_err());
                assert_eq!(
                    THREAD_STATE.with(|ts| ts.borrow().out_parcel.data_size()),
                    0,
                    "the queued commands went out and the request was rewound"
                );
            },
        );
    }

    /// Commands read from a lost connection are dropped unrun, a delivery's buffer given back.
    #[test]
    #[cfg(target_os = "linux")]
    #[serial_test::serial(binder)]
    fn the_unread_commands_of_a_lost_connection_are_dropped_and_their_buffers_freed() {
        ProcessState::init_default().expect("init_default");
        let mut buffer = [0u8; 8];
        let mut offsets = [0 as binder_size_t; 1];
        let mut tr = TransactionData::default();
        tr.buffer = buffer.as_mut_ptr() as _;
        tr.offsets = offsets.as_mut_ptr() as _;
        let address = tr.buffer;
        let (was_looper, mark) = THREAD_STATE.with(|ts| {
            let mut ts = ts.borrow_mut();
            // A looper does not flush: the `BC_FREE_BUFFER` of a forged address stays queued.
            let was_looper = std::mem::replace(&mut ts.is_looper, true);
            ts.in_parcel.set_data_size(0).expect("reset in_parcel");
            ts.in_parcel.set_data_position(0);
            let done = binder::BR_CLEAR_DEATH_NOTIFICATION_DONE;
            ts.in_parcel.write_cmd::<u32>(&done).expect("a command");
            ts.in_parcel.write_cmd::<u64>(&7).expect("its cookie");
            ts.in_parcel
                .write_cmd::<u32>(&binder::BR_REPLY)
                .expect("a command");
            ts.in_parcel.write_transaction(&tr).expect("its payload");
            ts.in_parcel.set_data_position(0);
            (was_looper, ts.unflushed_mark())
        });
        let seen = connections_lost();
        ProcessState::note_death_clear(7);

        discard_commands_of_a_lost_connection(seen);
        let kept = THREAD_STATE.with(|ts| !ts.borrow().in_parcel.is_empty());
        let clearing = ProcessState::death_clears_in_flight(7);
        discard_commands_of_a_lost_connection(seen + 1);
        // The discard may run under the death lock: it lists the clear-done and runs none.
        let owed = ProcessState::death_clears_in_flight(7);
        ProcessState::finish_owed_death_clears();
        let cleared = ProcessState::death_clears_in_flight(7);
        let (emptied, queued) = THREAD_STATE.with(|ts| {
            let queued = {
                let ts = ts.borrow();
                let bytes = ts.out_parcel.as_bytes().expect("the queued commands");
                bytes[mark.1..].to_vec()
            };
            discard_unflushed_commands(ts, mark, false);
            let mut ts = ts.borrow_mut();
            ts.is_looper = was_looper;
            (ts.in_parcel.is_empty(), queued)
        });

        assert!(kept, "no connection lost: the commands stay to be run");
        let counts = (clearing, owed, cleared);
        assert_eq!(counts, (1, 1, 0), "a clear's done is recorded later");
        assert!(
            emptied,
            "the reply of the lost connection is nobody's answer"
        );
        let mut free = CommandStream::new();
        free.write_cmd::<u32>(&binder::BC_FREE_BUFFER).unwrap();
        free.write_cmd::<binder_uintptr_t>(&address).unwrap();
        assert_eq!(queued, free.as_bytes().unwrap(), "its buffer goes back");
    }

    /// A TLS destructor after `THREAD_STATE`'s gets a new one; the proxy it drops is released.
    #[test]
    #[cfg(target_os = "android")]
    #[serial_test::serial(binder)]
    fn a_drop_after_the_teardown_leaves_no_ref_or_thread() {
        /// The driver's lines on handle 0 and on thread `tid`; `None` if its log cannot be read.
        fn driver_lines(tid: u32) -> Option<Vec<String>> {
            let pid = std::process::id();
            let log = std::fs::read_to_string(format!("/dev/binderfs/binder_logs/proc/{pid}"))
                .or_else(|_| {
                    std::fs::read_to_string(format!("/sys/kernel/debug/binder/proc/{pid}"))
                })
                .ok()?;
            let thread = format!("thread {tid}:");
            let lines = log.lines().map(str::trim);
            let about = lines.filter(|l| l.contains(": desc 0 ") || l.starts_with(&thread));
            Some(about.map(String::from).collect())
        }
        in_child_process(
            "thread_state::tests::a_drop_after_the_teardown_leaves_no_ref_or_thread",
            || {
                use std::sync::atomic::{AtomicI32, Ordering};
                const MARK: i32 = 0x5a5a;
                type Last = Box<dyn FnOnce() + Send>;
                struct Late(RefCell<Option<Last>>);
                impl Drop for Late {
                    fn drop(&mut self) {
                        if let Some(last) = self.0.borrow_mut().take() {
                            last();
                        }
                    }
                }
                thread_local! {
                    static LATE: Late = const { Late(RefCell::new(None)) };
                }
                ProcessState::init_default().expect("init_default");
                // Bionic destroys keys in index order, and this key is made before `LATE`'s.
                THREAD_STATE.with(|_| ());
                let found = Arc::new(AtomicI32::new(-1));
                let found_late = Arc::clone(&found);
                let (tid, while_held) = std::thread::spawn(move || {
                    LATE.with(|_| ());
                    let held = ProcessState::as_self()
                        .strong_proxy_for_handle(0)
                        .expect("a proxy for handle 0");
                    set_strict_mode_policy(MARK);
                    let last: Last = Box::new(move || {
                        let policy = THREAD_STATE.with(|ts| ts.borrow().strict_mode_policy);
                        found_late.store(policy, Ordering::SeqCst);
                        drop(held);
                    });
                    LATE.with(|late| *late.0.borrow_mut() = Some(last));
                    let link = std::fs::read_link("/proc/thread-self").expect("thread-self");
                    let tid = link.file_name().and_then(|name| name.to_str());
                    let tid: u32 = tid.and_then(|name| name.parse().ok()).expect("a tid");
                    (tid, driver_lines(tid))
                })
                .join()
                .expect("the thread and its destructors ran without a panic");
                assert_eq!(
                    found.load(Ordering::SeqCst),
                    0,
                    "not the marked ThreadState"
                );
                let Some(while_held) = while_held else {
                    eprintln!("the driver's log cannot be read: its ref and thread are unchecked");
                    return;
                };
                assert_eq!(
                    while_held.len(),
                    2,
                    "the ref and the thread: {while_held:?}"
                );
                assert_eq!(driver_lines(tid), Some(Vec::new()));
            },
        );
    }

    /// After `THREAD_STATE`'s teardown an `inc_*` and a lookup are refused; a dropped proxy sends.
    #[test]
    #[cfg(target_os = "linux")]
    #[serial_test::serial(binder)]
    fn after_the_teardown_an_inc_is_refused_and_a_drop_sends() {
        in_child_process(
            "thread_state::tests::after_the_teardown_an_inc_is_refused_and_a_drop_sends",
            || {
                // No such refs: the driver ignores counts on them, and only handle 0 is pinged.
                const NO_REF: u32 = 0x7fff_ffe0;
                type Last = Box<dyn FnOnce() + Send>;
                struct Late(RefCell<Option<Last>>);
                impl Drop for Late {
                    fn drop(&mut self) {
                        if let Some(last) = self.0.borrow_mut().take() {
                            last();
                        }
                    }
                }
                thread_local! {
                    static LATE: Late = const { Late(RefCell::new(None)) };
                }
                ProcessState::init_default().expect("init_default");
                std::thread::spawn(|| {
                    // Registered first, so destroyed after the `THREAD_STATE` the lookup touches.
                    LATE.with(|_| ());
                    let held = ProcessState::as_self()
                        .strong_proxy_for_handle(NO_REF)
                        .expect("a proxy for an unreferenced handle");
                    let last: Last = Box::new(move || {
                        assert!(THREAD_STATE.try_with(|_| ()).is_err(), "torn down first");
                        assert_eq!(
                            inc_strong_handle(NO_REF + 1),
                            Err(StatusCode::InvalidOperation)
                        );
                        let refused = ProcessState::as_self().strong_proxy_for_handle(NO_REF + 2);
                        assert_eq!(refused.err(), Some(StatusCode::InvalidOperation));
                        drop(held);
                    });
                    LATE.with(|late| *late.0.borrow_mut() = Some(last));
                })
                .join()
                .expect("the thread and its destructors ran without a panic");
            },
        );
    }

    /// A label with no NUL before an uninstalled page (`binder_vm_fault`: `SIGBUS`) is no sid.
    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn a_sid_copy_stops_at_a_page_it_cannot_read() {
        in_child_process(
            "thread_state::tests::a_sid_copy_stops_at_a_page_it_cannot_read",
            || {
                let page = rustix::param::page_size();
                let label = b"unconfined (enforce)";
                // The label ends the first page; a NUL waits right after the unreadable one.
                let pages = Pages::new(3, &[(page - label.len(), label), (2 * page, b"\0")], &[1]);
                let mapped = pages.range();
                let addr = mapped.start + page - label.len();
                assert_eq!(copy_c_string(addr, mapped.end), None);
                assert_eq!(sid_at(addr, true, mapped), None);
            },
        );
    }

    /// The copy crosses readable pages, stops at its bound, and runs only on SELinux.
    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn a_sid_copy_crosses_pages_and_keeps_to_its_bound() {
        let page = rustix::param::page_size();
        let context = b"u:r:system_server:s0\0";
        let expected = Some(CString::new("u:r:system_server:s0").unwrap());
        // Eight bytes in the first page, the rest and the NUL in the second.
        let pages = Pages::new(2, &[(page - 8, context)], &[]);
        let mapped = pages.range();
        let addr = mapped.start + page - 8;
        let nul = addr + context.len() - 1;

        assert_eq!(copy_c_string(addr, mapped.end), expected);
        assert_eq!(copy_c_string(addr, nul), None, "the NUL lies at the bound");
        assert_eq!(copy_c_string(addr, addr), None);
        assert_eq!(sid_at(addr, true, mapped.clone()), expected);
        assert_eq!(
            sid_at(addr, false, mapped.clone()),
            None,
            "a Smack or AppArmor host"
        );
        assert_eq!(
            sid_at(mapped.end, true, mapped),
            None,
            "outside the receive mapping"
        );
    }

    /// `(has_explicit, pid sign)` quadrants of AOSP `static_assert`s (IPCThreadState.cpp:530-560).
    #[test]
    fn test_calling_identity_token_pack_unpack_round_trip() {
        for &(has_explicit, uid, pid) in &[
            (true, 1000u32, 9999i32),
            (false, 1000u32, 9999i32),
            (true, 1000u32, -1i32),
            (false, 1000u32, -1i32),
            (true, 0u32, 0i32),
            (false, 0u32, 0i32),
        ] {
            let tok = pack_calling_identity(has_explicit, uid, pid);
            assert_eq!(
                unpack_has_explicit_identity(tok),
                has_explicit,
                "has_explicit ({has_explicit},{uid},{pid})"
            );
            assert_eq!(
                unpack_calling_uid(tok),
                uid,
                "uid ({has_explicit},{uid},{pid})"
            );
            assert_eq!(
                unpack_calling_pid(tok),
                pid,
                "pid ({has_explicit},{uid},{pid})"
            );
        }
    }

    /// Clear stamps own uid/pid and `has_explicit`; restore brings the originals back.
    #[test]
    #[cfg(target_os = "linux")]
    #[serial_test::serial(binder)]
    fn test_clear_and_restore_calling_identity_round_trip() {
        ProcessState::init_default().expect("init_default");
        let _guard = FakeTransactionGuard::install(1000, 9999, None);
        assert_eq!(get_calling_uid(), 1000);
        assert_eq!(get_calling_pid(), 9999);
        assert!(!has_explicit_identity());

        let token = clear_calling_identity();

        // After clear: calling identity is the current process.
        assert_eq!(get_calling_uid(), rustix::process::getuid().as_raw());
        assert_eq!(
            get_calling_pid(),
            rustix::process::getpid().as_raw_nonzero().get() as binder::pid_t
        );
        assert!(has_explicit_identity());
        assert!(get_calling_sid().is_none());

        restore_calling_identity(token);

        assert_eq!(get_calling_uid(), 1000);
        assert_eq!(get_calling_pid(), 9999);
        assert!(!has_explicit_identity());
    }

    /// Resets the policy at the end: later tests on this thread share the thread-local.
    #[test]
    #[cfg(target_os = "linux")]
    #[serial_test::serial(binder)]
    fn test_strict_mode_policy_round_trip() {
        ProcessState::init_default().expect("init_default");
        let saved = get_strict_mode_policy();
        set_strict_mode_policy(0x1234_5678);
        assert_eq!(get_strict_mode_policy(), 0x1234_5678);
        set_strict_mode_policy(saved);
        assert_eq!(get_strict_mode_policy(), saved);
    }

    const UNSET_UID: binder::uid_t = UNSET_WORK_SOURCE as binder::uid_t;

    /// Plan 10-9 AC-9.2; each `#[test]` runs on its own thread, so the thread-local starts unset.
    #[test]
    fn work_source_set_clear_restore_outside_a_transaction() {
        assert_eq!(get_calling_work_source_uid(), UNSET_UID);
        assert!(!should_propagate_work_source());

        let before_set = set_calling_work_source_uid(1234);
        assert_eq!(get_calling_work_source_uid(), 1234);
        assert!(should_propagate_work_source());

        let before_clear = clear_calling_work_source();
        assert_eq!(get_calling_work_source_uid(), UNSET_UID);
        assert!(
            should_propagate_work_source(),
            "clear sends the unset value on purpose, so it still propagates"
        );

        clear_propagate_work_source();
        assert!(!should_propagate_work_source());
        assert_eq!(get_calling_work_source_uid(), UNSET_UID);

        restore_calling_work_source(before_clear);
        assert_eq!(get_calling_work_source_uid(), 1234);
        assert!(should_propagate_work_source());

        restore_calling_work_source(before_set);
        assert_eq!(get_calling_work_source_uid(), UNSET_UID);
        assert!(
            !should_propagate_work_source(),
            "restoring an unset, non-propagating token must not turn propagation on"
        );
    }

    /// A received value reaches the handler but not the next hop unless the handler sets it again.
    #[test]
    fn work_source_received_value_does_not_propagate() {
        let token = set_calling_work_source_uid_without_propagation(77);
        assert_eq!(get_calling_work_source_uid(), 77);
        assert!(!should_propagate_work_source());
        restore_calling_work_source(token);
        assert_eq!(get_calling_work_source_uid(), UNSET_UID);
    }

    /// Nesting is how a server thread that is itself a client re-enters dispatch.
    #[test]
    fn work_source_dispatch_guard_resets_and_restores_when_nested() {
        set_calling_work_source_uid(10);
        {
            let _outer = WorkSourceDispatchGuard::enter();
            assert_eq!(get_calling_work_source_uid(), UNSET_UID);
            assert!(!should_propagate_work_source());
            set_calling_work_source_uid_without_propagation(20);
            set_calling_work_source_uid(30);
            {
                let _inner = WorkSourceDispatchGuard::enter();
                assert_eq!(get_calling_work_source_uid(), UNSET_UID);
                set_calling_work_source_uid(40);
            }
            assert_eq!(get_calling_work_source_uid(), 30);
            assert!(should_propagate_work_source());
        }
        assert_eq!(get_calling_work_source_uid(), 10);
        assert!(should_propagate_work_source());
    }

    #[test]
    fn work_source_dispatch_guard_restores_on_unwind() {
        set_calling_work_source_uid(10);
        let unwound = std::panic::catch_unwind(|| {
            let _guard = WorkSourceDispatchGuard::enter();
            set_calling_work_source_uid(99);
            panic!("handler panicked");
        });
        assert!(unwound.is_err());
        assert_eq!(get_calling_work_source_uid(), 10);
    }

    /// As AOSP `Parcel::writeInterfaceToken` (`Parcel.cpp:1136-1140`).
    #[test]
    fn work_source_is_written_to_the_request_header_only_when_propagating() {
        fn header_work_source() -> i32 {
            let mut p = Parcel::new();
            p.write_interface_token("x.y.IZ").unwrap();
            p.set_data_position(4);
            p.read::<i32>().unwrap()
        }
        assert_eq!(header_work_source(), UNSET_WORK_SOURCE);
        set_calling_work_source_uid(4321);
        assert_eq!(header_work_source(), 4321);
        clear_propagate_work_source();
        assert_eq!(header_work_source(), UNSET_WORK_SOURCE);
    }

    /// The driver reports an offset, not a command; the offset names the refused command.
    #[test]
    fn a_refused_command_is_named_from_the_offset_the_driver_stopped_at() {
        let mut out = CommandStream::new();
        out.write_cmd::<u32>(&binder::BC_INCREFS).unwrap();
        out.write_cmd::<u32>(&7u32).unwrap();
        let second = out.data_size();
        out.write_cmd::<u32>(&binder::BC_FREE_BUFFER).unwrap();
        out.write_cmd::<u32>(&0u32).unwrap();
        let total = out.data_size();

        out.set_data_position(4);
        let msg = describe_refused_command(&mut out, second, false);
        assert!(msg.contains("BC_FREE_BUFFER"), "{msg}");
        assert!(
            msg.contains(&format!("consumed {second} of {total}")),
            "{msg}"
        );
        assert_eq!(
            out.data_position(),
            4,
            "the probe must leave the read position where it found it"
        );

        assert_eq!(
            describe_refused_command(&mut out, total, false),
            format!("consumed {total} of {total}"),
            "a fully consumed buffer has no command to blame"
        );
    }

    /// An unset `errno` (0) reads as `Unknown`, without the panic of `from_raw_os_error(0)`.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn an_unset_errno_is_unknown_not_a_panic() {
        #[cfg(target_os = "android")]
        use libc::__errno as errno_location;
        #[cfg(target_os = "linux")]
        use libc::__errno_location as errno_location;
        // SAFETY: the calling thread's own `errno` slot, written with no other access in flight.
        unsafe { *errno_location() = 0 };
        assert_eq!(last_os_error_status(), StatusCode::Unknown);
        // SAFETY: as above.
        unsafe { *errno_location() = libc::EPERM };
        assert_eq!(last_os_error_status(), StatusCode::PermissionDenied);
    }

    /// A short write stops after the command that set `return_error`; the walk names that one.
    #[test]
    fn a_short_write_names_the_command_before_the_offset() {
        let mut out = CommandStream::new();
        out.write_cmd::<u32>(&binder::BC_INCREFS).unwrap();
        out.write_cmd::<u32>(&7u32).unwrap();
        out.write_cmd::<u32>(&binder::BC_TRANSACTION).unwrap();
        out.write_transaction(&TransactionData::default()).unwrap();
        let second = out.data_size();
        out.write_cmd::<u32>(&binder::BC_FREE_BUFFER).unwrap();
        out.write_cmd::<binder_uintptr_t>(&0).unwrap();

        out.set_data_position(4);
        let msg = describe_refused_command(&mut out, second, true);
        assert!(
            msg.contains("return_error at BC_TRANSACTION"),
            "the command that failed: {msg}"
        );
        assert!(msg.contains("stopped before BC_FREE_BUFFER"), "{msg}");
        assert_eq!(
            out.data_position(),
            4,
            "the walk restores the read position"
        );
        let msg = describe_refused_command(&mut out, second - 4, true);
        assert!(msg.contains("<no command ends at"), "{msg}");
    }
}
