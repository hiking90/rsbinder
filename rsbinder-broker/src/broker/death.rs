// Copyright 2026 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Death notifications: the driver's `binder_ref_death`.
//!
//! A process asks, for a handle it has and with a cookie of its own, to be
//! told when the handle's object loses its owner
//! (`BC_REQUEST_DEATH_NOTIFICATION`). One request a handle, as the driver
//! has it; a second is passed over.
//!
//! * When the owner ends, each request on its objects is queued for the
//!   asking process, in order with its calls, and read as `BR_DEAD_BINDER`
//!   with the cookie. A request on an object whose owner is already gone is
//!   queued at once. A read ends with a `BR_DEAD_BINDER`, as the driver's
//!   does: handling one can make calls.
//! * The process answers each with `BC_DEAD_BINDER_DONE`, by cookie; until
//!   then the notification counts as delivered and not done.
//! * `BC_CLEAR_DEATH_NOTIFICATION`, by handle and the same cookie, takes
//!   the request back and is confirmed with
//!   `BR_CLEAR_DEATH_NOTIFICATION_DONE`: at once to the thread that sent it
//!   if that thread is a looper, else queued for the process. A request
//!   whose death is already queued or delivered is confirmed only after its
//!   `BC_DEAD_BINDER_DONE`.
//! * A request goes with its handle: one whose handle loses its last count
//!   is forgotten, queued or delivered or not, and nothing is sent for it.
//!
//! What the driver logs and passes over is passed over here: a request or a
//! clear for a handle the process has not, a clear with another cookie, a
//! done for a cookie nothing was delivered with.

use super::{Action, Broker, ProcessId, ThreadId, Work};
use crate::wire::FromBroker;

/// A request, as the broker names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(super) struct DeathId(u64);

/// Where a request stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Stage {
    /// On its handle, with nothing to tell.
    Armed,
    /// The death is queued for the process; `cleared` if the request was taken back since.
    Queued { cleared: bool },
    /// The process was told and has not answered.
    Delivered { cleared: bool },
    /// Off its handle; the confirmation of that is queued for the process.
    Clearing,
}

pub(super) struct Death {
    pub(super) process: ProcessId,
    pub(super) cookie: u64,
    pub(super) stage: Stage,
}

impl<D> Broker<D> {
    /// `BC_REQUEST_DEATH_NOTIFICATION`.
    pub(super) fn request_death(&mut self, process: ProcessId, handle: u32, cookie: u64) {
        let id = DeathId(self.id());
        let Some(held) = self.ref_mut(process, handle) else {
            return;
        };
        if held.death.is_some() {
            return;
        }
        held.death = Some(id);
        let node = held.node;
        let dead = self.owner(node).is_none();
        let stage = Stage::Armed;
        let death = Death {
            process,
            cookie,
            stage,
        };
        self.deaths.insert(id, death);
        if dead {
            self.queue_death(id);
        }
    }

    /// The object behind an armed request lost its owner: the process is to be told.
    pub(super) fn queue_death(&mut self, id: DeathId) {
        let Some(death) = self.deaths.get_mut(&id) else {
            return;
        };
        let Some(state) = self.processes.get_mut(&death.process) else {
            return;
        };
        if death.stage != Stage::Armed {
            return;
        }
        death.stage = Stage::Queued { cleared: false };
        state.todo.push_back(Work::Death(id));
        self.woken.push(death.process);
    }

    /// `BC_CLEAR_DEATH_NOTIFICATION`, from `thread` or on the process's connection.
    pub(super) fn clear_death(
        &mut self,
        out: &mut Vec<Action<D>>,
        process: ProcessId,
        thread: Option<ThreadId>,
        handle: u32,
        cookie: u64,
    ) {
        let Some(id) = self.ref_mut(process, handle).and_then(|held| held.death) else {
            return;
        };
        let Some(death) = self.deaths.get_mut(&id) else {
            return;
        };
        if death.cookie != cookie {
            return;
        }
        // A death on its way or not yet answered is confirmed after its `BC_DEAD_BINDER_DONE`.
        if let Stage::Queued { cleared } | Stage::Delivered { cleared } = &mut death.stage {
            *cleared = true;
        } else {
            self.confirm_clear(out, thread, id);
        }
        if let Some(held) = self.ref_mut(process, handle) {
            held.death = None;
        }
    }

    /// `BC_DEAD_BINDER_DONE`: the oldest delivered notification with this cookie is done.
    pub(super) fn dead_binder_done(
        &mut self,
        out: &mut Vec<Action<D>>,
        process: ProcessId,
        thread: Option<ThreadId>,
        cookie: u64,
    ) {
        let Some(state) = self.processes.get_mut(&process) else {
            return;
        };
        let with_cookie = |id: &DeathId| self.deaths.get(id).is_some_and(|d| d.cookie == cookie);
        let Some(at) = state.delivered.iter().position(with_cookie) else {
            return;
        };
        let id = state.delivered.remove(at);
        let cleared = self.deaths.get_mut(&id).is_some_and(|death| {
            let cleared = death.stage == Stage::Delivered { cleared: true };
            death.stage = Stage::Armed;
            cleared
        });
        if cleared {
            self.confirm_clear(out, thread, id);
        }
    }

    /// `BR_CLEAR_DEATH_NOTIFICATION_DONE` is due: to `thread` now if a looper, else queued.
    fn confirm_clear(&mut self, out: &mut Vec<Action<D>>, thread: Option<ThreadId>, id: DeathId) {
        let looper = thread.filter(|thread| self.threads.get(thread).is_some_and(|t| t.looper));
        let Some(death) = self.deaths.get_mut(&id) else {
            return;
        };
        match (looper, self.processes.get_mut(&death.process)) {
            (Some(thread), _) => {
                let cookie = death.cookie;
                self.deaths.remove(&id);
                self.write(
                    out,
                    thread,
                    FromBroker::ClearDeathNotificationDone { cookie },
                );
            }
            (None, Some(state)) => {
                death.stage = Stage::Clearing;
                state.todo.push_back(Work::Death(id));
                self.woken.push(death.process);
            }
            (None, None) => {}
        }
    }

    /// A queued entry as a thread reads it: the frame, and whether the read ends with it.
    pub(super) fn death_work(&mut self, id: DeathId) -> Option<(FromBroker<'static>, bool)> {
        let death = self.deaths.get_mut(&id)?;
        let cookie = death.cookie;
        match death.stage {
            Stage::Queued { cleared } => {
                death.stage = Stage::Delivered { cleared };
                let state = self.processes.get_mut(&death.process)?;
                state.delivered.push(id);
                Some((FromBroker::DeadBinder { cookie }, true))
            }
            Stage::Clearing => {
                self.deaths.remove(&id);
                Some((FromBroker::ClearDeathNotificationDone { cookie }, false))
            }
            // An entry left behind by a request that has moved on.
            Stage::Armed | Stage::Delivered { .. } => None,
        }
    }

    /// `binder_cleanup_ref_olocked`: a request goes with its handle, wherever it stands.
    pub(super) fn drop_death(&mut self, id: DeathId) {
        let Some(death) = self.deaths.remove(&id) else {
            return;
        };
        if let Some(state) = self.processes.get_mut(&death.process) {
            state.delivered.retain(|other| *other != id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{Got, Net, To};
    use super::*;
    use crate::wire::ToBroker;

    impl<D> Broker<D> {
        /// Each request is on its handle or on its way out, and listed where it stands.
        pub(in crate::broker) fn check_deaths(&self) {
            let mut on_handle = Vec::new();
            for (process, state) in &self.processes {
                for id in state.handles.deaths() {
                    assert_eq!(self.deaths[&id].process, *process);
                    on_handle.push(id);
                }
                let told =
                    |id: &&DeathId| matches!(self.deaths[*id].stage, Stage::Delivered { .. });
                let mut told: Vec<DeathId> = self.deaths.keys().filter(told).copied().collect();
                told.retain(|id| self.deaths[id].process == *process);
                let mut listed = state.delivered.clone();
                told.sort();
                listed.sort();
                assert_eq!(told, listed, "{process:?}");
            }
            for (id, death) in &self.deaths {
                let state = self
                    .processes
                    .get(&death.process)
                    .expect("a request's process");
                let off = match death.stage {
                    Stage::Armed => false,
                    Stage::Queued { cleared } | Stage::Delivered { cleared } => cleared,
                    Stage::Clearing => true,
                };
                let held = on_handle.iter().filter(|other| *other == id).count();
                assert_eq!(held, usize::from(!off), "{id:?} is {:?}", death.stage);
                let queued = |work: &&Work| matches!(work, Work::Death(other) if other == id);
                let due = matches!(death.stage, Stage::Queued { .. } | Stage::Clearing);
                let entries = state.todo.iter().filter(queued).count();
                assert_eq!(entries, usize::from(due), "{id:?} is {:?}", death.stage);
            }
        }
    }

    /// A server with two objects, and a client with a looper thread and a plain one that hold both.
    struct World {
        net: Net,
        server: ProcessId,
        serving: ThreadId,
        client: ProcessId,
        looper: ThreadId,
        plain: ThreadId,
        /// The client's handles for the server's two objects.
        handles: [u32; 2],
    }

    fn world() -> World {
        let mut net = Net::default();
        let (_manager, hub) = net.manager();
        let server = net.join(20, 1020, false);
        let client = net.join(30, 1030, false);
        let serving = net.thread(server);
        let (looper, plain) = (net.thread(client), net.thread(client));
        net.send(looper, ToBroker::EnterLooper);
        let handles = [0x100, 0x200].map(|ptr| net.introduce(hub, serving, ptr, plain));
        // Only the client holds them: the manager gives its own up.
        for handle in [1, 2] {
            net.send(hub, ToBroker::Release(handle));
        }
        World {
            net,
            server,
            serving,
            client,
            looper,
            plain,
            handles,
        }
    }

    fn request(handle: u32, cookie: u64) -> ToBroker<'static> {
        ToBroker::RequestDeathNotification { handle, cookie }
    }

    fn clear(handle: u32, cookie: u64) -> ToBroker<'static> {
        ToBroker::ClearDeathNotification { handle, cookie }
    }

    /// Whoever asked is told once when the owner ends, one death a read, and answers each.
    #[test]
    fn a_death_is_told_to_whoever_asked_and_is_answered() {
        let mut w = world();
        let [first, second] = w.handles;
        assert_eq!(w.net.send(w.plain, request(first, 7)), []);
        assert_eq!(w.net.send(w.plain, request(second, 8)), []);
        // One request a handle: the second cookie is not the one told.
        w.net.send(w.looper, request(first, 99));
        w.net.send(w.plain, request(55, 1));
        assert_eq!(w.net.broker.deaths.len(), 2);

        w.net.wait(w.looper);
        assert_eq!(
            w.net.close_process(w.server),
            [
                (To::Closed(w.serving), vec![]),
                (To::Thread(w.looper), vec![Got::DeadBinder(7)])
            ]
        );
        assert_eq!(
            w.net.wait(w.looper),
            [(To::Thread(w.looper), vec![Got::DeadBinder(8)])]
        );
        assert_eq!(w.net.wait(w.looper), []);
        let delivered = |w: &World| w.net.broker.processes[&w.client].delivered.len();
        assert_eq!(delivered(&w), 2);
        w.net.send(w.plain, ToBroker::DeadBinderDone { cookie: 8 });
        w.net.send(w.plain, ToBroker::DeadBinderDone { cookie: 8 });
        w.net
            .send(w.plain, ToBroker::DeadBinderDone { cookie: 1234 });
        assert_eq!(
            delivered(&w),
            1,
            "a done answers one, and only one it was told"
        );
        w.net.send(w.looper, ToBroker::DeadBinderDone { cookie: 7 });
        assert_eq!(delivered(&w), 0);
        // The requests stay on their handles, with nothing more to tell.
        assert_eq!(w.net.wait(w.looper), []);
        assert_eq!(w.net.broker.deaths.len(), 2);
    }

    #[test]
    fn a_request_on_an_object_whose_owner_is_gone_is_told_at_once() {
        let mut w = world();
        w.net.close_process(w.server);
        w.net.wait(w.looper);
        assert_eq!(
            w.net.send(w.plain, request(w.handles[0], 7)),
            [(To::Thread(w.looper), vec![Got::DeadBinder(7)])]
        );
    }

    /// A request taken back is confirmed: at once to a looper, in the queue for anybody else.
    #[test]
    fn a_request_taken_back_is_confirmed() {
        let mut w = world();
        let [first, second] = w.handles;
        w.net.send(w.plain, request(first, 7));
        w.net.send(w.plain, request(second, 8));
        // Another cookie, or a handle with no request: nothing.
        assert_eq!(w.net.send(w.looper, clear(first, 8)), []);
        assert_eq!(w.net.send(w.looper, clear(55, 7)), []);
        assert_eq!(w.net.broker.deaths.len(), 2);

        assert_eq!(
            w.net.send(w.looper, clear(first, 7)),
            [(To::Thread(w.looper), vec![Got::ClearDone(7)])]
        );
        // From a thread that is no looper it waits for one that reads.
        assert_eq!(w.net.send(w.plain, clear(second, 8)), []);
        assert_eq!(
            w.net.wait(w.looper),
            [(To::Thread(w.looper), vec![Got::ClearDone(8)])]
        );
        assert!(w.net.broker.deaths.is_empty());
        // Nothing is told of a death after that; a new request can be made.
        w.net.send(w.plain, request(first, 9));
        let mut out = Vec::new();
        let on_process = w
            .net
            .broker
            .process_frame(w.client, clear(first, 9), &mut out);
        assert_eq!((on_process, w.net.seen(out)), (Ok(None), vec![]));
        // On the process's connection there is no thread to tell: queued.
        assert_eq!(
            w.net.wait(w.looper),
            [(To::Thread(w.looper), vec![Got::ClearDone(9)])]
        );
        w.net.wait(w.looper);
        assert_eq!(
            w.net.close_process(w.server),
            [(To::Closed(w.serving), vec![])]
        );
    }

    /// A request taken back after its object's owner ended is confirmed after the death is done.
    #[test]
    fn a_clear_that_crossed_the_death_is_confirmed_after_its_done() {
        let mut w = world();
        let [first, second] = w.handles;
        w.net.send(w.plain, request(first, 7));
        w.net.send(w.plain, request(second, 8));
        w.net.close_process(w.server);
        // Queued and not read yet: still told, then confirmed.
        assert_eq!(w.net.send(w.looper, clear(first, 7)), []);
        assert_eq!(
            w.net.wait(w.looper),
            [(To::Thread(w.looper), vec![Got::DeadBinder(7)])]
        );
        // Read and not answered: the same.
        assert_eq!(
            w.net.wait(w.looper),
            [(To::Thread(w.looper), vec![Got::DeadBinder(8)])]
        );
        assert_eq!(w.net.send(w.plain, clear(second, 8)), []);
        assert_eq!(
            w.net.send(w.looper, ToBroker::DeadBinderDone { cookie: 7 }),
            [(To::Thread(w.looper), vec![Got::ClearDone(7)])]
        );
        assert_eq!(
            w.net.send(w.plain, ToBroker::DeadBinderDone { cookie: 8 }),
            []
        );
        assert_eq!(
            w.net.wait(w.looper),
            [(To::Thread(w.looper), vec![Got::ClearDone(8)])]
        );
        assert!(w.net.broker.deaths.is_empty());
    }

    /// A request goes with its handle, queued or told or neither, and with its process.
    #[test]
    fn a_request_goes_with_its_handle() {
        let mut w = world();
        let [first, second] = w.handles;
        w.net.send(w.plain, request(first, 7));
        w.net.send(w.plain, request(second, 8));
        w.net.send(w.plain, ToBroker::IncRefs(second));
        w.net.send(w.plain, ToBroker::Release(first));
        assert_eq!(w.net.broker.deaths.len(), 1, "the first handle is gone");

        w.net.close_process(w.server);
        assert_eq!(
            w.net.wait(w.looper),
            [(To::Thread(w.looper), vec![Got::DeadBinder(8)])]
        );
        // Told and not answered, the handle goes: the answer finds nothing.
        w.net.send(w.plain, ToBroker::Release(second));
        w.net.send(w.plain, ToBroker::DecRefs(second));
        assert!(w.net.broker.deaths.is_empty());
        assert_eq!(
            w.net.send(w.looper, ToBroker::DeadBinderDone { cookie: 8 }),
            []
        );

        let mut w = world();
        w.net.send(w.plain, request(w.handles[0], 7));
        w.net.send(w.plain, request(w.handles[1], 8));
        w.net.send(w.plain, clear(w.handles[1], 8));
        w.net.close_process(w.client);
        assert!(w.net.broker.deaths.is_empty());
        assert_eq!(
            w.net.close_process(w.server),
            [(To::Closed(w.serving), vec![])]
        );
    }
}
