// Copyright 2026 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Whole-phase deadlines (plan 2-25 D3).
//!
//! A socket deadline (`SO_RCVTIMEO`, `SO_SNDTIMEO`) bounds one wait: a peer
//! that sends a byte every so often starts it over each time, so a handshake
//! read one byte at a time never ends. A [`PhaseDeadline`] bounds a phase as a
//! whole. When it passes, the deadline runs the connection's cut
//! ([`RpcTransport::shutdown_handle`](super::RpcTransport::shutdown_handle)),
//! which shuts the socket down: the read or write the phase is blocked in
//! fails, and the code that armed the deadline asks [`PhaseDeadline::fired`]
//! to report that failure as the deadline's.
//!
//! Each armed deadline has a thread of its own, which sleeps until the
//! deadline or the phase's end, whichever comes first, and then exits. The
//! RPC stack keeps no process-wide state (`rpc_server`'s
//! `rpc_stack_has_no_globals`), so there is no shared timer to hand it to. If
//! the thread cannot be started the deadline does nothing and says so in the
//! log: the socket deadlines still bound each wait.
//!
//! The cut runs under the deadline's lock, and disarming takes the same lock,
//! so once [`PhaseDeadline::disarm`] has returned `true` the cut never runs.
//! Dropping a deadline disarms it, so an early return ends the phase too.
//!
//! [`PhaseDeadline::arm_with`] makes the cut only when a duration is set,
//! since making one duplicates the socket's fd. A duration too long for an
//! [`Instant`] to hold (`Duration::MAX`, which the timeout setters accept)
//! arms no deadline, as `SO_RCVTIMEO` saturates such a value to "never".

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use super::{RpcError, RpcResult};

/// A zero duration is not a deadline (plan 17 C-2 rule 2), wherever an RPC deadline is set:
/// `Io(EINVAL)`, which a caller sees as `BadValue`. `None` waits without bound on purpose.
pub(crate) fn refuse_zero(timeout: Option<Duration>, what: &str) -> RpcResult<()> {
    if timeout.is_some_and(|d| d.is_zero()) {
        log::error!(
            "rsbinder RPC: {what} was given a zero duration, which is not a deadline; pass a \
             positive duration, or `None` to wait indefinitely on purpose"
        );
        return Err(RpcError::Io(rustix::io::Errno::INVAL.into()));
    }
    Ok(())
}

/// An optional deadline read without a lock: nanoseconds, 0 for none.
///
/// A duration past `u64::MAX` ns (584 years) saturates, and a zero one reads back as none, so
/// whoever stores one refuses zero first ([`refuse_zero`]).
#[derive(Debug, Default)]
pub(crate) struct AtomicDeadline(AtomicU64);

impl AtomicDeadline {
    pub(crate) fn store(&self, deadline: Option<Duration>) {
        let ns = deadline.map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX));
        self.0.store(ns, Ordering::Relaxed);
    }

    pub(crate) fn load(&self) -> Option<Duration> {
        match self.0.load(Ordering::Relaxed) {
            0 => None,
            ns => Some(Duration::from_nanos(ns)),
        }
    }
}

/// What a deadline runs when it passes: shut the connection down.
pub(crate) type Cut = Box<dyn FnOnce() + Send>;

enum State {
    Armed(Cut),
    Disarmed,
    Fired,
}

struct Shared {
    state: Mutex<State>,
    ended: Condvar,
}

impl Shared {
    /// The deadline thread: wait for the phase's end until `at`, then cut if it has not ended.
    fn watch(&self, at: Instant) {
        let mut state = self.state.lock().expect("deadline state poisoned");
        loop {
            if !matches!(*state, State::Armed(_)) {
                return;
            }
            let Some(left) = at
                .checked_duration_since(Instant::now())
                .filter(|l| !l.is_zero())
            else {
                break;
            };
            state = self
                .ended
                .wait_timeout(state, left)
                .expect("deadline state poisoned")
                .0;
        }
        if let State::Armed(cut) = std::mem::replace(&mut *state, State::Fired) {
            cut();
        }
    }
}

/// A deadline on a whole phase of one connection, disarmed on drop; see the module doc.
pub(crate) struct PhaseDeadline {
    shared: Option<Arc<Shared>>,
    at: Option<Instant>,
}

impl PhaseDeadline {
    /// No deadline: `disarm` is `true`, `fired` is `false`.
    pub(crate) fn none() -> Self {
        PhaseDeadline {
            shared: None,
            at: None,
        }
    }

    /// Run `cut` once `after` has passed, unless the phase is disarmed first.
    pub(crate) fn arm(after: Duration, cut: Cut) -> Self {
        // Beyond what an `Instant` holds: never passes (module doc).
        let Some(at) = Instant::now().checked_add(after) else {
            return Self::none();
        };
        let shared = Arc::new(Shared {
            state: Mutex::new(State::Armed(cut)),
            ended: Condvar::new(),
        });
        let watching = Arc::clone(&shared);
        let spawned = std::thread::Builder::new()
            .name("rpc-deadline".into())
            .spawn(move || watching.watch(at));
        match spawned {
            Ok(_) => PhaseDeadline {
                shared: Some(shared),
                at: Some(at),
            },
            Err(e) => {
                log::warn!(
                    "rsbinder RPC: cannot start a deadline thread ({e}); this phase is bounded \
                     per wait only"
                );
                Self::none()
            }
        }
    }

    /// `after` with the cut `cut` makes, or none if either is missing; `cut` runs only on `after`.
    pub(crate) fn arm_with(after: Option<Duration>, cut: impl FnOnce() -> Option<Cut>) -> Self {
        match after.and_then(|after| cut().map(|cut| (after, cut))) {
            Some((after, cut)) => Self::arm(after, cut),
            None => Self::none(),
        }
    }

    /// End the phase: `true` if it ended in time, `false` if the deadline already cut it.
    pub(crate) fn disarm(&mut self) -> bool {
        let Some(shared) = self.shared.take() else {
            return true;
        };
        let mut state = shared.state.lock().expect("deadline state poisoned");
        if let State::Fired = *state {
            return false;
        }
        *state = State::Disarmed;
        drop(state);
        shared.ended.notify_one();
        true
    }

    /// `disarm` that keeps what was left (inner `None`: no deadline); `None` if the cut ran.
    pub(crate) fn stop(&mut self) -> Option<Option<Duration>> {
        let left = self
            .at
            .take()
            .map(|at| at.saturating_duration_since(Instant::now()));
        self.disarm().then_some(left)
    }

    /// Whether the deadline passed and cut the connection (before `disarm`).
    pub(crate) fn fired(&self) -> bool {
        self.shared.as_ref().is_some_and(|shared| {
            let state = shared.state.lock().expect("deadline state poisoned");
            matches!(*state, State::Fired)
        })
    }
}

impl Drop for PhaseDeadline {
    fn drop(&mut self) {
        self.disarm();
    }
}

impl std::fmt::Debug for PhaseDeadline {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PhaseDeadline")
            .field("armed", &self.shared.is_some())
            .field("fired", &self.fired())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn counting() -> (Arc<AtomicUsize>, Cut) {
        let cuts = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&cuts);
        (
            cuts,
            Box::new(move || {
                counter.fetch_add(1, Ordering::SeqCst);
            }),
        )
    }

    fn wait_for(f: impl Fn() -> bool) -> bool {
        let until = Instant::now() + Duration::from_secs(5);
        while Instant::now() < until {
            if f() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        f()
    }

    #[test]
    fn a_deadline_that_passes_cuts_once() {
        let (cuts, cut) = counting();
        let mut d = PhaseDeadline::arm(Duration::from_millis(30), cut);
        assert!(wait_for(|| d.fired()), "the deadline never fired");
        assert_eq!(cuts.load(Ordering::SeqCst), 1);
        assert!(!d.disarm(), "a phase the deadline cut did not end in time");
    }

    #[test]
    fn a_phase_that_ends_in_time_is_never_cut() {
        let (cuts, cut) = counting();
        // Inside the sleep below, so a disarm that leaves the cut armed fails the test.
        let mut d = PhaseDeadline::arm(Duration::from_millis(300), cut);
        assert!(d.disarm());
        std::thread::sleep(Duration::from_millis(600));
        assert_eq!(cuts.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn dropping_the_deadline_disarms_it() {
        let (cuts, cut) = counting();
        drop(PhaseDeadline::arm(Duration::from_millis(300), cut));
        std::thread::sleep(Duration::from_millis(600));
        assert_eq!(cuts.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn stopping_disarms_and_keeps_what_was_left() {
        let (_, cut) = counting();
        let mut long = PhaseDeadline::arm(Duration::from_secs(10), cut);
        // Time spent armed, so a `stop` that returns the full period fails the bound below.
        std::thread::sleep(Duration::from_millis(100));
        let left = long.stop().expect("stopped in time").expect("armed");
        assert!(
            left > Duration::ZERO && left <= Duration::from_millis(9_900),
            "{left:?}"
        );

        let (cuts, cut) = counting();
        // Inside the sleep below, so a `stop` that leaves the cut armed fails the test.
        let mut d = PhaseDeadline::arm(Duration::from_millis(300), cut);
        assert!(d.stop().is_some());
        std::thread::sleep(Duration::from_millis(600));
        assert_eq!(cuts.load(Ordering::SeqCst), 0);

        let (_, cut) = counting();
        let mut cut_already = PhaseDeadline::arm(Duration::from_millis(1), cut);
        assert!(wait_for(|| cut_already.fired()), "the deadline never fired");
        assert_eq!(cut_already.stop(), None);
        assert_eq!(PhaseDeadline::none().stop(), Some(None));
    }

    #[test]
    fn a_deadline_past_what_an_instant_holds_is_none() {
        let (cuts, cut) = counting();
        let mut d = PhaseDeadline::arm(Duration::MAX, cut);
        assert!(!d.fired());
        assert!(d.disarm());
        assert_eq!(cuts.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn no_cut_means_no_deadline() {
        let mut d = PhaseDeadline::arm_with(Some(Duration::from_millis(1)), || None);
        std::thread::sleep(Duration::from_millis(20));
        assert!(!d.fired());
        assert!(d.disarm());
    }
}
