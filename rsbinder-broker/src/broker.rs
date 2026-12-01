// Copyright 2026 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The broker's state: who is connected, and which call waits for whom.
//!
//! [`Broker`] is a state machine with no I/O in it. Whatever owns the
//! sockets tells it what happened — a process connected, a frame arrived on
//! a connection, a connection closed — and it answers with [`Action`]s: the
//! frames to write and to which connection. It never blocks and never
//! fails for lack of a peer; a frame that breaks the protocol is a
//! [`Violation`], on which the caller closes the connection it came from.
//!
//! The rules are the binder driver's (`drivers/android/binder.c`), kept one
//! for one so that the code above the driver in rsbinder sees the same
//! commands in the same order on either:
//!
//! * A synchronous call goes to a thread of the target process that waits
//!   with nothing else to do, or queues for the first one that does
//!   (`binder_proc_transaction`).
//! * A call made while handling another goes to the thread, anywhere up
//!   the chain of callers, that belongs to the target process: a call back
//!   into a process runs on the thread that is waiting for it
//!   (`binder_transaction`, the walk over `from_parent`).
//! * A caller is told its call was taken (`BR_TRANSACTION_COMPLETE`) only
//!   with the next frame it gets, the reply as a rule, as the driver
//!   defers it.
//! * A reply is taken from the thread that is handling the call and from
//!   no other, and goes to the thread that made it.
//! * A caller whose call can no longer be answered — its handler's thread
//!   or process ended, or the call was still queued when the process
//!   ended — gets `BR_DEAD_REPLY`. Where the caller is gone too, the
//!   failure goes up the chain to the first caller still there
//!   (`binder_send_failed_reply`).
//! * The objects of a parcel are made the receiver's on the way: a local
//!   object becomes the receiver's handle for it, a handle the receiver's
//!   handle for the same object or, at its owner, the object again. A
//!   handle is the lowest free number of its process, and the same object
//!   has the same handle for as long as the process holds it.
//! * An object's owner is told when it gains its first reference and when
//!   it loses its last, as the driver counts them; a delivered parcel holds
//!   a reference to each object in it, and to the object it was sent to,
//!   until its receiver returns it with `BC_FREE_BUFFER`.
//! * A oneway call is complete for its sender as soon as it is taken, names
//!   no caller to its receiver and is on no thread's stack. Those for one
//!   object are given one at a time, the next when the parcel of the one
//!   before is returned (`binder_proc_transaction`, `binder_free_buf`); a
//!   receiver that never returns a parcel, or a thread that ends with one
//!   unread, holds up that object's oneway calls for good, as on the driver.
//!   A parcel whose descriptors the receiver had no numbers for is returned
//!   at once, as the driver frees its buffer, and holds up nothing.
//! * A transaction or a reply whose descriptors the broker's own process
//!   had no numbers for fails alone ([`Broker::thread_frame_lost`]): its
//!   sender, or the caller a reply was for, gets `BR_FAILED_REPLY`, and the
//!   connection stays. The driver has no such failure: it moves the files
//!   without numbers of its own.
//! * A process receives at most the bytes it asked for at a time, counted
//!   from when a parcel is taken for it until it returns the parcel, each
//!   parcel rounded as the driver sizes its buffer; oneway calls have half
//!   of that (`binder_alloc_new_buf`). A parcel that does not fit fails its
//!   transaction with `BR_FAILED_REPLY`.
//!
//! What the broker cannot see, it does not copy. The driver puts a call on
//! a thread's stack when the thread reads it; the broker does so when it
//! sends it. For a process that follows the protocol the two are the same
//! order. One that answers a call while its caller has an unread call of
//! its own is refused here (`BR_FAILED_REPLY`) where the driver might take
//! the reply.
//!
//! * A process that asked is told when the owner of an object it has a
//!   handle for ends (`BR_DEAD_BINDER`), answers that it has seen it, and
//!   can take the request back; the rules are in the `death` module.
//!
//! * A process is asked for one more thread (`BR_SPAWN_LOOPER`) at the end
//!   of what a looper of its is sent, when that leaves no thread of the
//!   process waiting, no such request is out and fewer threads have
//!   registered for one than [`ToBroker::SetMaxThreads`] allowed
//!   (`binder_thread_read`). The request goes first in what is sent.
//! * File descriptors go with their parcel: the `n`-th `BINDER_TYPE_FD`
//!   object is the `n`-th descriptor, and the broker hands them on with the
//!   frame that delivers the parcel ([`Action::ToThread`]). A call may carry
//!   them to an object first sent with `FLAT_BINDER_FLAG_ACCEPTS_FDS`, a
//!   reply to a call made with `TF_ACCEPT_FDS`; any other fails with
//!   `BR_FAILED_REPLY` (`binder_translate_fd`). The driver takes a
//!   descriptor out of the sender's table by the number in the object; here
//!   the number means nothing, and a parcel that would be delivered with a
//!   count of descriptors other than its descriptor objects is a
//!   [`Violation::Descriptors`].
//!
//! Not carried: the scatter-gather objects (`BINDER_TYPE_PTR`,
//! `BINDER_TYPE_FDA`), which fail their transaction; freezing, the oneway
//! spam report, extended errors and security contexts, which have no frame.

mod death;
pub(crate) mod ids;
mod object;
mod refs;
mod state;

use std::collections::{BTreeMap, VecDeque};
use std::fmt;

use self::death::{Death, DeathId};
use self::ids::IdMap;
use self::refs::{Buffer, Handles, NodeId, NodeState, Refused};
use crate::wire::{FromBroker, Incoming, Node, Offsets, Outgoing, ToBroker};
use crate::wire::{MAX_RECEIVE_LIMIT, NOTHING_TO_RETURN, REPLY_WANTS_COMPLETE, VERSION};

const TF_ONE_WAY: u32 = 0x01;
const TF_ACCEPT_FDS: u32 = 0x10;

// Linux `asm-generic/errno-base.h`, the numbering the wire's statuses use.
const EPERM: i32 = 1;
const EBUSY: i32 = 16;

/// The least a process is given to receive into: a page, the least the driver maps.
const MIN_RECEIVE_LIMIT: u32 = 4096;

/// A connected process, as the broker names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ProcessId(u64);

/// A thread's connection, as the broker names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ThreadId(u64);

/// Who is at the other end of a process's connection, as the socket
/// reported it when the process connected. Every call the process makes
/// carries these.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Peer {
    /// The process id, or 0 where the system gives none.
    pub pid: i32,
    /// The effective user id.
    pub euid: u32,
}

/// What the owner of the sockets does next. `D` is a file descriptor as that
/// owner holds one; the broker only passes them on.
#[derive(Debug, PartialEq, Eq)]
pub enum Action<D> {
    /// Write `frames`, one frame or several back to back, to the process's
    /// connection.
    ToProcess {
        /// The process.
        process: ProcessId,
        /// The bytes to write.
        frames: Vec<u8>,
    },
    /// Write `frames` to a thread's connection.
    ToThread {
        /// The thread.
        thread: ThreadId,
        /// The bytes to write.
        frames: Vec<u8>,
        /// The file descriptors of the one transaction or reply among
        /// `frames`, in the order of its `BINDER_TYPE_FD` objects; none
        /// when it carries none.
        descriptors: Vec<D>,
        /// Where in `frames` that frame starts: the byte the descriptors
        /// are sent with.
        descriptors_at: usize,
    },
    /// Close a thread's connection: its process is gone. The broker has
    /// already forgotten the thread; no [`Broker::thread_closed`] is owed.
    CloseThread(ThreadId),
}

/// A frame that breaks the protocol. The connection it came on is closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Violation {
    /// The broker has no such process or thread.
    UnknownConnection,
    /// A process's first frame was not [`ToBroker::Hello`].
    HelloExpected,
    /// A second [`ToBroker::Hello`].
    HelloRepeated,
    /// The process speaks this version, not [`VERSION`].
    Version(u32),
    /// A frame for a thread's connection came on a process's, or the other
    /// way round.
    WrongConnection,
    /// A [`ToBroker::Wait`] that claims more frames read than were sent.
    WaitAhead {
        /// What the frame claimed.
        consumed: u64,
        /// What the broker has sent.
        sent: u64,
    },
    /// A transaction or a reply whose file descriptors are not one for each
    /// `BINDER_TYPE_FD` object it lists.
    Descriptors {
        /// The `BINDER_TYPE_FD` objects listed.
        objects: usize,
        /// The descriptors that came with the frame.
        sent: usize,
    },
}

impl fmt::Display for Violation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Violation::UnknownConnection => write!(f, "a frame on a connection the broker has not"),
            Violation::HelloExpected => write!(f, "a frame before the hello"),
            Violation::HelloRepeated => write!(f, "a second hello"),
            Violation::Version(version) => {
                write!(
                    f,
                    "protocol version {version}, where the broker speaks {VERSION}"
                )
            }
            Violation::WrongConnection => write!(f, "a frame on the wrong kind of connection"),
            Violation::WaitAhead { consumed, sent } => {
                write!(
                    f,
                    "a wait that has read {consumed} frames of the {sent} sent"
                )
            }
            Violation::Descriptors { objects, sent } => {
                write!(
                    f,
                    "{sent} file descriptors for {objects} descriptor objects"
                )
            }
        }
    }
}

impl std::error::Error for Violation {}

/// One entry of a thread's call stack, the driver's `transaction_stack`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Entry {
    /// A call this thread made and waits on.
    Made(u64),
    /// A call this thread was given and has not answered.
    Handling(u64),
}

/// What a thread is sent with the next frame it gets and not before: the driver's deferred work.
enum Owed {
    /// `BR_TRANSACTION_COMPLETE` for a call taken.
    Complete,
    /// What the thread's process is told of a node it sent, if `ticket` is still the node's.
    Node { node: NodeId, ticket: u64 },
}

/// What waits for any thread of a process: the driver's `proc->todo`.
enum Work {
    Call(u64),
    /// A death, or the confirmation of a request taken back, as the request stands when read.
    Death(DeathId),
    /// What the process is told of a node of its own, if `ticket` is still the node's.
    Node {
        node: NodeId,
        ticket: u64,
    },
}

struct Thread {
    process: ProcessId,
    /// The last entry is the top.
    stack: Vec<Entry>,
    /// Frames written to this connection, [`FromBroker::ThreadOk`] included.
    sent: u64,
    /// The last [`ToBroker::Wait`] had read all of `sent`, and nothing went out since.
    reading: bool,
    /// It sent `BC_ENTER_LOOPER` or `BC_REGISTER_LOOPER`.
    looper: bool,
    /// In the order it came to be owed.
    owed: Vec<Owed>,
}

struct Process {
    peer: Peer,
    /// Connected from inside the broker's own process: may be the context manager.
    local: bool,
    greeted: bool,
    receive_limit: u32,
    threads: Vec<ThreadId>,
    /// Oldest first.
    todo: VecDeque<Work>,
    /// Threads that read with nothing to do, longest wait first.
    waiting: VecDeque<ThreadId>,
    /// The deaths the process was told of and has not answered, oldest first.
    delivered: Vec<DeathId>,
    /// Deliveries not yet returned with [`ToBroker::FreeBuffer`], and what each holds.
    buffers: IdMap<u64, Buffer>,
    /// The bytes of `receive_limit` taken by parcels delivered or on their way.
    used: usize,
    /// The part of `used` that oneway calls take: at most half the limit, as the driver has it.
    used_oneway: usize,
    /// `BINDER_SET_MAX_THREADS`: how many threads the process may be asked to start.
    max_threads: u32,
    /// A `BR_SPAWN_LOOPER` is out and no thread has registered for it yet: 0 or 1.
    requested: u32,
    /// The threads that registered after being asked for.
    started: u32,
    /// The process's own objects that it has sent, by the first of their two names.
    nodes: BTreeMap<u64, NodeId>,
    handles: Handles,
}

/// A call from when it is taken until it is answered or fails; a oneway call, until given.
struct Call<D> {
    /// The caller, gone when the broker has no such thread any more; `None` for a oneway call.
    from: Option<ThreadId>,
    /// What the caller was handling when it made this call.
    from_parent: Option<u64>,
    to: ProcessId,
    target: Node,
    code: u32,
    flags: u32,
    sender: Peer,
    /// The parcel, its objects already the target's, until the call is given to a thread.
    data: Vec<u8>,
    offsets: Vec<u8>,
    /// What the parcel holds, until the call is given to a thread and the process has it.
    held: Option<Buffer>,
    /// The parcel's file descriptors, until the call is given to a thread.
    descriptors: Vec<D>,
}

/// The broker's state. See the [module](self) for the rules it keeps.
///
/// `D` is a file descriptor as the owner of the sockets holds one, an
/// `OwnedFd` as a rule. The broker keeps the descriptors of a transaction
/// from when it takes the frame until it hands them back in
/// [`Action::ToThread`], and drops those of a transaction that fails or
/// whose target ends first.
pub struct Broker<D> {
    processes: IdMap<ProcessId, Process>,
    threads: IdMap<ThreadId, Thread>,
    calls: IdMap<u64, Call<D>>,
    nodes: IdMap<NodeId, NodeState>,
    /// The node handle 0 names.
    context_manager: Option<NodeId>,
    deaths: IdMap<DeathId, Death>,
    /// Processes whose queue gained an entry since they were last served.
    woken: Vec<ProcessId>,
    last_id: u64,
}

fn put(frames: &mut Vec<u8>, frame: FromBroker<'_>) {
    frame.encode(frames).expect(
        "a frame the broker builds is within the wire's limits: sizes are checked when taken",
    );
}

impl<D> Default for Broker<D> {
    fn default() -> Self {
        Broker {
            processes: IdMap::default(),
            threads: IdMap::default(),
            calls: IdMap::default(),
            nodes: IdMap::default(),
            context_manager: None,
            deaths: IdMap::default(),
            woken: Vec::new(),
            last_id: 0,
        }
    }
}

impl<D> Broker<D> {
    /// A broker nobody is connected to.
    pub fn new() -> Self {
        Self::default()
    }

    fn id(&mut self) -> u64 {
        self.last_id += 1;
        self.last_id
    }

    /// A process connected. `local` is for a connection made inside the
    /// broker's own process, the only kind that may become the context
    /// manager. The process is expected to send [`ToBroker::Hello`] first.
    pub fn connect(&mut self, peer: Peer, local: bool) -> ProcessId {
        let process = ProcessId(self.id());
        self.processes.insert(
            process,
            Process {
                peer,
                local,
                greeted: false,
                receive_limit: 0,
                threads: Vec::new(),
                todo: VecDeque::new(),
                waiting: VecDeque::new(),
                delivered: Vec::new(),
                buffers: IdMap::default(),
                used: 0,
                used_oneway: 0,
                max_threads: 0,
                requested: 0,
                started: 0,
                nodes: BTreeMap::new(),
                handles: Handles::default(),
            },
        );
        process
    }

    /// A frame arrived on a process's connection.
    ///
    /// [`ToBroker::AddThread`] returns the new thread, which the caller
    /// binds to the file descriptor that came with the frame.
    ///
    /// # Errors
    ///
    /// A [`Violation`]; the caller closes the connection and reports it
    /// with [`process_closed`](Self::process_closed).
    pub fn process_frame(
        &mut self,
        process: ProcessId,
        frame: ToBroker<'_>,
        out: &mut Vec<Action<D>>,
    ) -> Result<Option<ThreadId>, Violation> {
        let taken = self.on_process(process, frame, out);
        self.settle(out);
        taken
    }

    fn on_process(
        &mut self,
        process: ProcessId,
        frame: ToBroker<'_>,
        out: &mut Vec<Action<D>>,
    ) -> Result<Option<ThreadId>, Violation> {
        let state = self
            .processes
            .get_mut(&process)
            .ok_or(Violation::UnknownConnection)?;
        if let ToBroker::Hello {
            version,
            receive_limit,
        } = frame
        {
            if state.greeted {
                return Err(Violation::HelloRepeated);
            }
            if version != VERSION {
                return Err(Violation::Version(version));
            }
            state.greeted = true;
            state.receive_limit = receive_limit.clamp(MIN_RECEIVE_LIMIT, MAX_RECEIVE_LIMIT);
            let mut frames = Vec::new();
            let answer = FromBroker::HelloOk {
                version: VERSION,
                receive_limit: state.receive_limit,
            };
            put(&mut frames, answer);
            out.push(Action::ToProcess { process, frames });
            return Ok(None);
        }
        if !state.greeted {
            return Err(Violation::HelloExpected);
        }
        let answer = match frame {
            ToBroker::SetMaxThreads(max) => {
                state.max_threads = max;
                None
            }
            ToBroker::AddThread => {
                let thread = ThreadId(self.id());
                self.processes
                    .get_mut(&process)
                    .ok_or(Violation::UnknownConnection)?
                    .threads
                    .push(thread);
                self.threads.insert(
                    thread,
                    Thread {
                        process,
                        stack: Vec::new(),
                        sent: 0,
                        reading: false,
                        looper: false,
                        owed: Vec::new(),
                    },
                );
                self.write(out, thread, FromBroker::ThreadOk);
                return Ok(Some(thread));
            }
            ToBroker::SetContextManager { flags } => Some(FromBroker::Status(if !state.local {
                -EPERM
            } else if self.context_manager.is_some() {
                -EBUSY
            } else {
                self.make_manager(process, flags);
                0
            })),
            ToBroker::NodeInfoForRef { handle } => {
                let (status, strong, weak) = self.node_info(process, handle);
                Some(FromBroker::NodeInfo {
                    status,
                    strong,
                    weak,
                })
            }
            ToBroker::State => {
                let (status, text) = self.state_text(process);
                let text = text.as_bytes();
                let mut frames = Vec::new();
                put(&mut frames, FromBroker::State { status, text });
                out.push(Action::ToProcess { process, frames });
                None
            }
            other => {
                if !self.on_either(out, process, None, other) {
                    return Err(Violation::WrongConnection);
                }
                None
            }
        };
        if let Some(answer) = answer {
            let mut frames = Vec::new();
            put(&mut frames, answer);
            out.push(Action::ToProcess { process, frames });
        }
        Ok(None)
    }

    /// A frame that needs no thread, taken on either kind of connection; `false` for any other.
    fn on_either(
        &mut self,
        out: &mut Vec<Action<D>>,
        process: ProcessId,
        thread: Option<ThreadId>,
        frame: ToBroker<'_>,
    ) -> bool {
        match frame {
            ToBroker::RequestDeathNotification { handle, cookie } => {
                self.request_death(process, handle, cookie);
            }
            ToBroker::ClearDeathNotification { handle, cookie } => {
                self.clear_death(out, process, thread, handle, cookie);
            }
            ToBroker::DeadBinderDone { cookie } => {
                self.dead_binder_done(out, process, thread, cookie);
            }
            ToBroker::FreeBuffer(buffer) => {
                let buffer = self
                    .processes
                    .get_mut(&process)
                    .and_then(|state| state.buffers.remove(&buffer));
                // A number the process was not given is passed over; the driver logs and goes on.
                if let Some(buffer) = buffer {
                    self.next_oneway(process, &buffer);
                    self.release(process, buffer);
                }
            }
            ToBroker::IncRefs(handle) => self.count(process, handle, true, false),
            ToBroker::Acquire(handle) => self.count(process, handle, true, true),
            ToBroker::Release(handle) => self.count(process, handle, false, true),
            ToBroker::DecRefs(handle) => self.count(process, handle, false, false),
            // From any thread, as on the driver: one with no connection uses its process's.
            ToBroker::IncRefsDone(node) => self.count_done(process, node, false),
            ToBroker::AcquireDone(node) => self.count_done(process, node, true),
            _ => return false,
        }
        true
    }

    /// A frame arrived on a thread's connection, and with it `descriptors`,
    /// the file descriptors its header counts.
    ///
    /// # Errors
    ///
    /// A [`Violation`]; the caller closes the connection and reports it
    /// with [`thread_closed`](Self::thread_closed).
    pub fn thread_frame(
        &mut self,
        thread: ThreadId,
        frame: ToBroker<'_>,
        descriptors: Vec<D>,
        out: &mut Vec<Action<D>>,
    ) -> Result<(), Violation> {
        let taken = self.on_thread(thread, frame, descriptors, out);
        self.settle(out);
        taken
    }

    fn on_thread(
        &mut self,
        thread: ThreadId,
        frame: ToBroker<'_>,
        descriptors: Vec<D>,
        out: &mut Vec<Action<D>>,
    ) -> Result<(), Violation> {
        let state = self
            .threads
            .get_mut(&thread)
            .ok_or(Violation::UnknownConnection)?;
        let process = state.process;
        match frame {
            ToBroker::EnterLooper => {
                state.looper = true;
                Ok(())
            }
            ToBroker::RegisterLooper => {
                state.looper = true;
                // One that nobody asked for is a looper all the same, as on the driver.
                if let Some(process) = self.processes.get_mut(&process) {
                    if process.requested > 0 {
                        process.requested -= 1;
                        process.started += 1;
                    }
                }
                Ok(())
            }
            ToBroker::ExitLooper => {
                // It reads no more for its process, though it said it would with its last reply.
                state.reading = false;
                if let Some(process) = self.processes.get_mut(&process) {
                    process.waiting.retain(|other| *other != thread);
                }
                Ok(())
            }
            ToBroker::Wait { consumed } => {
                if consumed > state.sent {
                    return Err(Violation::WaitAhead {
                        consumed,
                        sent: state.sent,
                    });
                }
                state.reading = consumed == state.sent;
                self.offer(out, thread);
                Ok(())
            }
            ToBroker::Transaction(call) => self.call(out, thread, call, Some(descriptors)),
            ToBroker::Reply(reply) => self.reply(out, thread, reply, Some(descriptors)),
            ToBroker::FreeBuffer(_)
            | ToBroker::IncRefs(_)
            | ToBroker::Acquire(_)
            | ToBroker::Release(_)
            | ToBroker::DecRefs(_)
            | ToBroker::IncRefsDone(_)
            | ToBroker::AcquireDone(_)
            | ToBroker::RequestDeathNotification { .. }
            | ToBroker::ClearDeathNotification { .. }
            | ToBroker::DeadBinderDone { .. } => {
                self.on_either(out, process, Some(thread), frame);
                Ok(())
            }
            ToBroker::Hello { .. }
            | ToBroker::SetMaxThreads(_)
            | ToBroker::AddThread
            | ToBroker::SetContextManager { .. }
            | ToBroker::NodeInfoForRef { .. }
            | ToBroker::State => Err(Violation::WrongConnection),
        }
    }

    /// A transaction or a reply arrived on a thread's connection without the file descriptors
    /// its header counts: the system had no numbers for them where the broker reads. It fails as
    /// one whose descriptors were refused (`BR_FAILED_REPLY` to the thread that waits on it) and
    /// the connection stays, as a delivery the driver cannot install fails alone (plan 23).
    ///
    /// # Errors
    ///
    /// A [`Violation`] for any other frame, which carries no descriptors on a thread's connection;
    /// the caller closes the connection and reports it with [`thread_closed`](Self::thread_closed).
    pub fn thread_frame_lost(
        &mut self,
        thread: ThreadId,
        frame: ToBroker<'_>,
        out: &mut Vec<Action<D>>,
    ) -> Result<(), Violation> {
        let taken = match frame {
            ToBroker::Transaction(call) => self.call(out, thread, call, None),
            ToBroker::Reply(reply) => self.reply(out, thread, reply, None),
            _ => Err(Violation::WrongConnection),
        };
        self.settle(out);
        taken
    }

    /// A connection `process` sent for a thread did not arrive: the system had no number for it
    /// where the broker reads. The thread may be the one the process was asked for with
    /// `BR_SPAWN_LOOPER`, which then never registers, so the request counts as not made and the
    /// next looper short of company is asked again. A thread that was not asked for and is lost
    /// this way costs one request more than the driver would make.
    pub fn thread_lost(&mut self, process: ProcessId) {
        if let Some(process) = self.processes.get_mut(&process) {
            process.requested = 0;
        }
    }

    /// The process a thread is of, while the broker has the thread.
    pub fn process_of(&self, thread: ThreadId) -> Option<ProcessId> {
        self.threads.get(&thread).map(|state| state.process)
    }

    /// A frame that came on a thread's connection after the broker let go of the thread
    /// ([`thread_closed`](Self::thread_closed)), as the owner of the sockets reads that
    /// connection to its end. One that needs no thread (a buffer returned, a reference count, a
    /// death notification or its answer) is taken as the process's, as on the process's
    /// connection; any other was for the thread and is dropped, its descriptors with it.
    ///
    /// Returns `false` once the process is gone: nothing more on the connection is anyone's.
    pub fn orphan_frame(
        &mut self,
        process: ProcessId,
        frame: ToBroker<'_>,
        out: &mut Vec<Action<D>>,
    ) -> bool {
        if !self.processes.contains_key(&process) {
            return false;
        }
        self.on_either(out, process, None, frame);
        self.settle(out);
        true
    }

    /// A thread's connection closed: the driver's `BINDER_THREAD_EXIT`.
    pub fn thread_closed(&mut self, thread: ThreadId, out: &mut Vec<Action<D>>) {
        if let Some(process) = self.threads.get(&thread).map(|state| state.process) {
            if let Some(process) = self.processes.get_mut(&process) {
                process.threads.retain(|other| *other != thread);
                process.waiting.retain(|other| *other != thread);
            }
        }
        self.release_thread(out, thread);
        self.settle(out);
    }

    /// A process's connection closed: the process is dead. Its threads'
    /// connections are closed with it ([`Action::CloseThread`]).
    pub fn process_closed(&mut self, process: ProcessId, out: &mut Vec<Action<D>>) {
        let Some(state) = self.processes.remove(&process) else {
            return;
        };
        if self.context_manager.and_then(|node| self.owner(node)) == Some(process) {
            self.context_manager = None;
        }
        for thread in state.threads {
            self.release_thread(out, thread);
            out.push(Action::CloseThread(thread));
        }
        // What its parcels held goes with its nodes and handles: nothing is released one by one.
        self.forget(process, state.nodes, state.handles);
        self.deaths.retain(|_, death| death.process != process);
        for work in state.todo {
            if let Work::Call(call) = work {
                self.fail(out, call, FromBroker::DeadReply);
            }
        }
        self.settle(out);
    }

    /// Serves each process whose queue gained an entry: the driver's wake-up of a waiting thread.
    fn settle(&mut self, out: &mut Vec<Action<D>>) {
        while let Some(process) = self.woken.pop() {
            while let Some(thread) = self.take_waiter(process) {
                if !self.feed(out, thread) {
                    // Every entry had come to nothing: the thread waits on.
                    if let Some(state) = self.processes.get_mut(&process) {
                        state.waiting.push_front(thread);
                    }
                    break;
                }
            }
        }
    }

    /// The longest-waiting thread of `process` that is free, off the list of those waiting.
    fn take_waiter(&mut self, process: ProcessId) -> Option<ThreadId> {
        let waiting = std::mem::take(&mut self.processes.get_mut(&process)?.waiting);
        let mut free = waiting.into_iter().filter(|thread| self.is_free(*thread));
        let first = free.next();
        let rest: VecDeque<ThreadId> = free.collect();
        self.processes.get_mut(&process)?.waiting = rest;
        first
    }

    /// Writes `frame` to `thread`, after what it is owed.
    fn write(&mut self, out: &mut Vec<Action<D>>, thread: ThreadId, frame: FromBroker<'_>) {
        let mut frames = Vec::new();
        put(&mut frames, frame);
        self.write_frames(out, thread, frames, 1);
    }

    /// Writes a transaction or a reply to `thread` as `write` does, its descriptors with it.
    fn write_parcel(
        &mut self,
        out: &mut Vec<Action<D>>,
        thread: ThreadId,
        frame: FromBroker<'_>,
        descriptors: Vec<D>,
    ) {
        let mut last = Vec::new();
        put(&mut last, frame);
        let len = last.len();
        if !self.write_frames(out, thread, last, 1) {
            return;
        }
        let Some(Action::ToThread {
            frames,
            descriptors: with,
            descriptors_at,
            ..
        }) = out.last_mut()
        else {
            return;
        };
        (*with, *descriptors_at) = (descriptors, frames.len() - len);
    }

    /// Writes `count` encoded frames to `thread`, after what it is owed in the order it came due.
    fn write_frames(
        &mut self,
        out: &mut Vec<Action<D>>,
        thread: ThreadId,
        last: Vec<u8>,
        count: u64,
    ) -> bool {
        let Some(state) = self.threads.get_mut(&thread) else {
            return false;
        };
        let owed = std::mem::take(&mut state.owed);
        let mut frames = Vec::new();
        let mut sent = count;
        for one in owed {
            match one {
                Owed::Complete => {
                    put(&mut frames, FromBroker::TransactionComplete);
                    sent += 1;
                }
                Owed::Node { node, ticket } => sent += self.node_work(node, ticket, &mut frames),
            }
        }
        frames.extend_from_slice(&last);
        // What was owed had come to nothing, and nothing came with it: no write, no read ended.
        if frames.is_empty() {
            return true;
        }
        let Some(state) = self.threads.get_mut(&thread) else {
            return false;
        };
        state.sent += sent;
        let was_reading = std::mem::take(&mut state.reading);
        if let Some(process) = self.processes.get_mut(&state.process) {
            if was_reading {
                process.waiting.retain(|other| *other != thread);
            }
            // The end of `binder_thread_read`: a looper that leaves nobody waiting asks for one.
            let short = process.waiting.is_empty() && process.started < process.max_threads;
            if state.looper && process.requested == 0 && short {
                process.requested = 1;
                state.sent += 1;
                let rest = std::mem::take(&mut frames);
                put(&mut frames, FromBroker::SpawnLooper);
                frames.extend_from_slice(&rest);
            }
        }
        let (descriptors, descriptors_at) = (Vec::new(), 0);
        out.push(Action::ToThread {
            thread,
            frames,
            descriptors,
            descriptors_at,
        });
        true
    }

    /// `binder_available_for_proc_work_ilocked`: reads, nothing unread, no call in progress.
    fn is_free(&self, thread: ThreadId) -> bool {
        self.threads
            .get(&thread)
            .is_some_and(|state| state.reading && state.stack.is_empty() && state.owed.is_empty())
    }

    /// A thread began to read: gives it what its process has queued, or lists it as waiting.
    fn offer(&mut self, out: &mut Vec<Action<D>>, thread: ThreadId) {
        if !self.is_free(thread) || self.feed(out, thread) {
            return;
        }
        let waiting = self
            .threads
            .get(&thread)
            .and_then(|state| self.processes.get_mut(&state.process))
            .map(|process| &mut process.waiting);
        if let Some(waiting) = waiting.filter(|waiting| !waiting.contains(&thread)) {
            waiting.push_back(thread);
        }
    }

    /// One read of the driver's: the process's queue up to and with its first call; if it wrote.
    fn feed(&mut self, out: &mut Vec<Action<D>>, thread: ThreadId) -> bool {
        let mut wrote = false;
        loop {
            let work = self
                .threads
                .get(&thread)
                .and_then(|state| self.processes.get_mut(&state.process))
                .and_then(|process| process.todo.pop_front());
            match work {
                None => return wrote,
                Some(Work::Call(call)) => {
                    if self.deliver(out, call, thread) {
                        return true;
                    }
                }
                Some(Work::Death(death)) => {
                    if let Some((frame, last)) = self.death_work(death) {
                        self.write(out, thread, frame);
                        wrote = true;
                        // `BR_DEAD_BINDER` ends the driver's read: handling it can make calls.
                        if last {
                            return true;
                        }
                    }
                }
                Some(Work::Node { node, ticket }) => {
                    let mut frames = Vec::new();
                    let count = self.node_work(node, ticket, &mut frames);
                    if count > 0 {
                        self.write_frames(out, thread, frames, count);
                        wrote = true;
                    }
                }
            }
        }
    }

    /// Gives `call` to `thread`, on whose stack it is from here; `false` if either is gone.
    fn deliver(&mut self, out: &mut Vec<Action<D>>, call: u64, thread: ThreadId) -> bool {
        if !self.threads.contains_key(&thread) {
            return false;
        }
        let Some(mut taken) = self.calls.remove(&call) else {
            return false;
        };
        // The driver names a caller that is still there, and none for a oneway call.
        let caller = taken.from.filter(|from| self.threads.contains_key(from));
        let incoming = Incoming {
            buffer: call,
            target: taken.target,
            code: taken.code,
            flags: taken.flags,
            sender_pid: caller.map_or(0, |_| taken.sender.pid),
            sender_euid: taken.sender.euid,
            data: &taken.data,
            offsets: Offsets::from_le_bytes(&taken.offsets).unwrap_or(Offsets::EMPTY),
            fd_count: u16::try_from(taken.descriptors.len()).unwrap_or(u16::MAX),
        };
        let descriptors = std::mem::take(&mut taken.descriptors);
        self.write_parcel(out, thread, FromBroker::Transaction(incoming), descriptors);
        let held = taken.held.take();
        let state = self.threads.get_mut(&thread);
        let process = state
            .as_ref()
            .and_then(|state| self.processes.get_mut(&state.process));
        if let (Some(process), Some(held)) = (process, held) {
            process.buffers.insert(call, held);
        }
        // A oneway call is over once a thread has it; another waits on the thread's stack.
        if let (Some(state), Some(_)) = (state, taken.from) {
            state.stack.push(Entry::Handling(call));
            (taken.data, taken.offsets) = (Vec::new(), Vec::new());
            self.calls.insert(call, taken);
        }
        true
    }

    /// `binder_free_buf`: with a oneway call's parcel returned, the next one for its node is due.
    fn next_oneway(&mut self, process: ProcessId, returned: &Buffer) {
        let node = returned.target.filter(|_| returned.oneway);
        let Some(node) = node.and_then(|node| self.nodes.get_mut(&node)) else {
            return;
        };
        match (
            node.oneway_waiting.pop_front(),
            self.processes.get_mut(&process),
        ) {
            (Some(call), Some(state)) => {
                state.todo.push_back(Work::Call(call));
                self.woken.push(process);
            }
            _ => node.oneway_busy = false,
        }
    }

    /// Whether `process` has room for a parcel of `size` bytes, a oneway call's if `oneway`.
    fn has_room(&self, process: ProcessId, size: usize, oneway: bool) -> bool {
        self.processes.get(&process).is_some_and(|state| {
            let limit = state.receive_limit as usize;
            state.used.saturating_add(size) <= limit
                && (!oneway || state.used_oneway.saturating_add(size) <= limit / 2)
        })
    }

    /// Takes the room of a parcel on its way to `process`; `release` gives it back.
    fn take_room(&mut self, process: ProcessId, parcel: &Buffer) {
        if let Some(state) = self.processes.get_mut(&process) {
            state.used += parcel.size;
            if parcel.oneway {
                state.used_oneway += parcel.size;
            }
        }
    }

    /// A parcel's bytes with its objects made `to`'s, and what it holds; `Ok(None)` fails its call.
    fn carry(
        &mut self,
        thread: ThreadId,
        to: ProcessId,
        parcel: &Outgoing<'_>,
        fds: bool,
        sent: usize,
    ) -> Result<Option<(Vec<u8>, Buffer)>, Violation> {
        let from = self
            .threads
            .get(&thread)
            .ok_or(Violation::UnknownConnection)?
            .process;
        let mut data = parcel.data.to_vec();
        match self.translate(from, thread, to, &mut data, parcel.offsets, fds) {
            // A parcel that would be delivered has a descriptor for each descriptor object.
            Ok((held, objects)) if objects != sent || usize::from(parcel.fd_count) != sent => {
                self.release_held(to, held);
                Err(Violation::Descriptors { objects, sent })
            }
            Ok((held, _)) => {
                let (size, oneway) = (size_of_parcel(parcel), parcel.flags & TF_ONE_WAY != 0);
                let target = None;
                Ok(Some((
                    data,
                    Buffer {
                        target,
                        held,
                        size,
                        oneway,
                    },
                )))
            }
            Err(Refused) => Ok(None),
        }
    }

    /// `BC_TRANSACTION`; `descriptors` `None` if lost. A call not taken is answered to its caller.
    fn call(
        &mut self,
        out: &mut Vec<Action<D>>,
        caller: ThreadId,
        call: Outgoing<'_>,
        descriptors: Option<Vec<D>>,
    ) -> Result<(), Violation> {
        let oneway = call.flags & TF_ONE_WAY != 0;
        let state = self
            .threads
            .get(&caller)
            .ok_or(Violation::UnknownConnection)?;
        let (from, top) = (state.process, state.stack.last().copied());
        let (node, target) = match self.target(from, call.handle) {
            Ok(target) => target,
            Err(refusal) => {
                self.write(out, caller, refusal);
                return Ok(());
            }
        };
        // A thread that waits on a call of its own makes no other until that one is answered.
        let from_parent = match top {
            Some(Entry::Made(_)) if !oneway => {
                self.write(out, caller, FromBroker::FailedReply);
                return Ok(());
            }
            Some(Entry::Handling(handling)) if !oneway => Some(handling),
            _ => None,
        };
        let (Some(sender), Some((name, fds))) = (
            self.processes.get(&from).map(|process| process.peer),
            self.nodes
                .get(&node)
                .map(|node| (node.name, node.accepts_fds)),
        ) else {
            self.write(out, caller, FromBroker::DeadReply);
            return Ok(());
        };
        if !self.has_room(target, size_of_parcel(&call), oneway) {
            self.write(out, caller, FromBroker::FailedReply);
            return Ok(());
        }
        // Where the driver would fail a descriptor it cannot take (`binder_translate_fd`).
        let Some(descriptors) = descriptors else {
            self.write(out, caller, FromBroker::FailedReply);
            return Ok(());
        };
        let carried = self.carry(caller, target, &call, fds, descriptors.len())?;
        let Some((data, mut held)) = carried else {
            self.write(out, caller, FromBroker::FailedReply);
            return Ok(());
        };
        self.hold_target(node);
        held.target = Some(node);
        self.take_room(target, &held);
        // The thread, up the chain of callers, that belongs to the target and waits on this chain.
        let mut waiter = None;
        let mut link = from_parent;
        while let Some(taken) = link.and_then(|id| self.calls.get(&id)) {
            let from_target = |from: &ThreadId| {
                let state = self.threads.get(from);
                state.is_some_and(|state| state.process == target)
            };
            if let Some(from) = taken.from.filter(from_target) {
                waiter = Some(from);
                break;
            }
            link = taken.from_parent;
        }

        let id = self.id();
        self.calls.insert(
            id,
            Call {
                from: (!oneway).then_some(caller),
                from_parent,
                to: target,
                target: name,
                code: call.code,
                flags: call.flags,
                sender,
                data,
                offsets: call.offsets.as_le_bytes().to_vec(),
                held: Some(held),
                descriptors,
            },
        );
        if oneway {
            // One at a time for a node: the next is due when this one's parcel is returned.
            let turn = self.nodes.get_mut(&node).is_some_and(|node| {
                if node.oneway_busy {
                    node.oneway_waiting.push_back(id);
                }
                !std::mem::replace(&mut node.oneway_busy, true)
            });
            if turn {
                self.hand(out, id, target, None);
            }
            // Not put off as a call's is: nothing else will be sent to the caller for this one.
            self.write(out, caller, FromBroker::TransactionComplete);
            return Ok(());
        }
        if let Some(state) = self.threads.get_mut(&caller) {
            state.stack.push(Entry::Made(id));
            state.owed.push(Owed::Complete);
        }
        self.hand(out, id, target, waiter);
        Ok(())
    }

    /// `binder_proc_transaction`: to `thread`, else the longest-waiting free one, else the queue.
    fn hand(
        &mut self,
        out: &mut Vec<Action<D>>,
        call: u64,
        to: ProcessId,
        thread: Option<ThreadId>,
    ) {
        let given = match thread.or_else(|| self.take_waiter(to)) {
            Some(thread) => self.deliver(out, call, thread),
            None => false,
        };
        if !given {
            if let Some(process) = self.processes.get_mut(&to) {
                process.todo.push_back(Work::Call(call));
            }
        }
    }

    /// A reply was taken: its completion if it `wants` one, else its replier's own to make.
    fn reply_taken(&mut self, out: &mut Vec<Action<D>>, replier: ThreadId, wants: bool) {
        // Asked for, it goes behind what the replier is owed: the driver's order.
        if wants {
            self.write(out, replier, FromBroker::TransactionComplete);
            return;
        }
        let state = self.threads.get(&replier);
        if state.is_some_and(|state| !state.owed.is_empty()) {
            self.write_frames(out, replier, Vec::new(), 0);
        }
    }

    /// `BC_REPLY`: from the call's handler to its caller; `descriptors` `None` if lost.
    fn reply(
        &mut self,
        out: &mut Vec<Action<D>>,
        replier: ThreadId,
        reply: Outgoing<'_>,
        descriptors: Option<Vec<D>>,
    ) -> Result<(), Violation> {
        let wants = reply.flags & REPLY_WANTS_COMPLETE != 0;
        let state = self
            .threads
            .get_mut(&replier)
            .ok_or(Violation::UnknownConnection)?;
        let Some(Entry::Handling(id)) = state.stack.last().copied() else {
            self.write(out, replier, FromBroker::FailedReply);
            return Ok(());
        };
        // Off the replier's stack before anything is checked, as the driver takes it.
        state.stack.pop();
        let euid = self
            .processes
            .get(&state.process)
            .map_or(0, |process| process.peer.euid);
        let caller = self.calls.get(&id).and_then(|call| call.from);
        let caller_state = caller.and_then(|caller| self.threads.get(&caller));
        // The caller waits on something else: the reply is refused and the call stays as it is.
        if caller_state.is_some_and(|state| state.stack.last() != Some(&Entry::Made(id))) {
            self.write(out, replier, FromBroker::FailedReply);
            return Ok(());
        }
        let to = caller_state.map(|state| state.process);
        let (Some(caller), Some(to)) = (caller, to) else {
            self.reply_taken(out, replier, wants);
            self.fail(out, id, FromBroker::DeadReply);
            return Ok(());
        };
        // `TF_ACCEPT_FDS` on the call is what lets its reply carry them.
        let fds = self
            .calls
            .get(&id)
            .is_some_and(|call| call.flags & TF_ACCEPT_FDS != 0);
        let carried = match &descriptors {
            Some(sent) if self.has_room(to, size_of_parcel(&reply), false) => {
                match self.carry(replier, to, &reply, fds, sent.len()) {
                    Ok(carried) => carried,
                    // Off the replier's stack already: its thread's end will not answer the call.
                    Err(violation) => {
                        self.fail(out, id, FromBroker::DeadReply);
                        return Err(violation);
                    }
                }
            }
            _ => None,
        };
        self.reply_taken(out, replier, wants);
        let Some((data, mut held)) = carried else {
            self.fail(out, id, FromBroker::FailedReply);
            return Ok(());
        };
        // The driver counts no reply as oneway, whatever its flags say.
        held.oneway = false;
        self.calls.remove(&id);
        if let Some(state) = self.threads.get_mut(&caller) {
            state.stack.pop();
        }
        // A reply that holds nothing is the caller's from here: no number, nothing to return.
        let buffer = if held.held.is_empty() {
            NOTHING_TO_RETURN
        } else {
            self.take_room(to, &held);
            let buffer = self.id();
            if let Some(process) = self.processes.get_mut(&to) {
                process.buffers.insert(buffer, held);
            }
            buffer
        };
        let incoming = Incoming {
            buffer,
            target: Node { ptr: 0, cookie: 0 },
            code: reply.code,
            flags: reply.flags & !REPLY_WANTS_COMPLETE,
            sender_pid: 0,
            sender_euid: euid,
            data: &data,
            offsets: reply.offsets,
            fd_count: reply.fd_count,
        };
        let descriptors = descriptors.unwrap_or_default();
        self.write_parcel(out, caller, FromBroker::Reply(incoming), descriptors);
        Ok(())
    }

    /// `binder_send_failed_reply`: `refusal` to the first caller left, from `call` up its chain.
    fn fail(&mut self, out: &mut Vec<Action<D>>, call: u64, refusal: FromBroker<'static>) {
        let mut link = Some(call);
        while let Some(id) = link {
            let Some(mut over) = self.calls.remove(&id) else {
                return;
            };
            // A parcel no thread was given gives back what it holds; a process that is gone has.
            if let Some(held) = over.held.take() {
                if self.processes.contains_key(&over.to) {
                    self.release(over.to, held);
                }
            }
            if let Some(from) = over.from {
                if let Some(state) = self.threads.get_mut(&from) {
                    state.stack.retain(|entry| *entry != Entry::Made(id));
                    self.write(out, from, refusal);
                    return;
                }
            }
            link = over.from_parent;
        }
    }

    /// `binder_thread_release`: fails the call the thread was handling; what it was owed goes.
    fn release_thread(&mut self, out: &mut Vec<Action<D>>, thread: ThreadId) {
        let Some(state) = self.threads.remove(&thread) else {
            return;
        };
        // The calls it made stay until answered: its id is never given again, so they find nobody.
        for owed in state.owed {
            if let Owed::Node { node, ticket } = owed {
                self.unqueue(node, ticket);
            }
        }
        if let Some(Entry::Handling(id)) = state.stack.last() {
            self.fail(out, *id, FromBroker::DeadReply);
        }
    }
}

/// `sanitized_size`: the room a parcel takes, its data and offsets, 8 bytes at least.
fn size_of_parcel(parcel: &Outgoing<'_>) -> usize {
    let data = parcel.data.len().next_multiple_of(8);
    data.saturating_add(parcel.offsets.as_le_bytes().len())
        .max(8)
}

#[cfg(test)]
mod tests {
    use super::object::{self, Object};
    use super::*;
    use crate::wire::{Header, HEADER_LEN};

    const EINVAL: i32 = 22;

    /// The tests pass numbers where the owner of the sockets passes file descriptors.
    pub(super) type D = u32;

    /// A frame the broker wrote, with what a test compares.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) enum Got {
        HelloOk(u32),
        ThreadOk,
        Status(i32),
        /// The status, the strong count and the weak count.
        NodeInfo(i32, u32, u32),
        /// The status and the text.
        State(i32, String),
        Complete,
        Dead,
        Failed,
        Call {
            buffer: u64,
            target: Node,
            code: u32,
            pid: i32,
            euid: u32,
            data: Vec<u8>,
            offsets: Vec<u64>,
        },
        Reply {
            buffer: u64,
            pid: i32,
            euid: u32,
            data: Vec<u8>,
            offsets: Vec<u64>,
        },
        IncRefs(Node),
        Acquire(Node),
        Release(Node),
        DecRefs(Node),
        /// `BR_DEAD_BINDER`, with its cookie.
        DeadBinder(u64),
        /// `BR_CLEAR_DEATH_NOTIFICATION_DONE`, with its cookie.
        ClearDone(u64),
        /// `BR_SPAWN_LOOPER`.
        Spawn,
    }

    impl Got {
        /// The objects of a delivered parcel, in the order of its offsets.
        pub(super) fn objects(&self) -> Vec<Object> {
            let (Got::Call { data, offsets, .. } | Got::Reply { data, offsets, .. }) = self else {
                panic!("no parcel in {self:?}");
            };
            let read = |offset: &u64| object::read(data, *offset).expect("an object");
            offsets.iter().map(read).collect()
        }

        /// The handle a delivered parcel's only object is.
        pub(super) fn handle(&self) -> u32 {
            match self.objects()[..] {
                [Object::Handle { handle, .. }] => handle,
                ref other => panic!("no single handle in {other:?}"),
            }
        }

        pub(super) fn buffer(&self) -> u64 {
            let (Got::Call { buffer, .. } | Got::Reply { buffer, .. }) = self else {
                panic!("no parcel in {self:?}");
            };
            *buffer
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum To {
        Process(ProcessId),
        Thread(ThreadId),
        Closed(ThreadId),
    }

    /// The two names a test's local object `ptr` has, and the flags it is sent with.
    pub(super) fn name(ptr: u64) -> Node {
        Node {
            ptr,
            cookie: ptr + 1,
        }
    }

    pub(super) const FLAGS: u32 = 0x17f;

    /// A parcel as a test sends it: bytes, with objects among them.
    #[derive(Default, Clone)]
    pub(super) struct Parcel {
        pub(super) data: Vec<u8>,
        pub(super) offsets: Vec<u8>,
        flags: u32,
        /// The `BINDER_TYPE_FD` objects in it: the descriptors sent with it.
        fds: u16,
    }

    impl Parcel {
        /// Sent with `TF_ACCEPT_FDS`: its reply may carry descriptors.
        pub(super) fn accepting(mut self) -> Self {
            self.flags |= TF_ACCEPT_FDS;
            self
        }

        /// A `BINDER_TYPE_FD` object, and one more descriptor to send.
        pub(super) fn fd(mut self) -> Self {
            self.fds += 1;
            self.object(Object::Fd)
        }

        /// The numbers that stand for its descriptors.
        pub(super) fn descriptors(&self) -> Vec<D> {
            (0..D::from(self.fds)).map(|n| 40 + n).collect()
        }

        /// Sent with `TF_ONE_WAY`.
        pub(super) fn oneway(mut self) -> Self {
            self.flags |= TF_ONE_WAY;
            self
        }

        pub(super) fn bytes(mut self, bytes: &[u8]) -> Self {
            self.data.extend_from_slice(bytes);
            self
        }

        pub(super) fn object(mut self, object: Object) -> Self {
            self.offsets
                .extend_from_slice(&(self.data.len() as u64).to_le_bytes());
            self.bytes(&object::tests::bytes(object, FLAGS))
        }

        /// One more offset, whatever is or is not there.
        pub(super) fn offset_at(mut self, offset: u64) -> Self {
            self.offsets.extend_from_slice(&offset.to_le_bytes());
            self
        }

        /// A strong local object.
        pub(super) fn binder(self, ptr: u64) -> Self {
            self.object(Object::Binder {
                strong: true,
                name: name(ptr),
            })
        }

        /// A strong handle.
        pub(super) fn handle(self, handle: u32) -> Self {
            self.object(Object::Handle {
                strong: true,
                handle,
            })
        }

        fn outgoing(&self, handle: u32, code: u32) -> Outgoing<'_> {
            Outgoing {
                handle,
                code,
                flags: self.flags,
                data: &self.data,
                offsets: Offsets::from_le_bytes(&self.offsets).expect("offsets of 8 bytes"),
                fd_count: self.fds,
            }
        }
    }

    fn decode(mut bytes: &[u8]) -> Vec<Got> {
        let mut got = Vec::new();
        while !bytes.is_empty() {
            let header = Header::decode(*bytes.first_chunk::<HEADER_LEN>().expect("a header"))
                .expect("header");
            let (body, rest) = bytes[HEADER_LEN..].split_at(header.body_len as usize);
            bytes = rest;
            got.push(match FromBroker::decode(header, body).expect("a frame") {
                FromBroker::HelloOk { receive_limit, .. } => Got::HelloOk(receive_limit),
                FromBroker::ThreadOk => Got::ThreadOk,
                FromBroker::Status(status) => Got::Status(status),
                FromBroker::NodeInfo {
                    status,
                    strong,
                    weak,
                } => Got::NodeInfo(status, strong, weak),
                FromBroker::State { status, text } => {
                    Got::State(status, String::from_utf8(text.to_vec()).expect("UTF-8"))
                }
                FromBroker::TransactionComplete => Got::Complete,
                FromBroker::DeadReply => Got::Dead,
                FromBroker::FailedReply => Got::Failed,
                FromBroker::Transaction(call) => Got::Call {
                    buffer: call.buffer,
                    target: call.target,
                    code: call.code,
                    pid: call.sender_pid,
                    euid: call.sender_euid,
                    data: call.data.to_vec(),
                    offsets: call.offsets.iter().collect(),
                },
                FromBroker::Reply(reply) => Got::Reply {
                    buffer: reply.buffer,
                    pid: reply.sender_pid,
                    euid: reply.sender_euid,
                    data: reply.data.to_vec(),
                    offsets: reply.offsets.iter().collect(),
                },
                FromBroker::IncRefs(node) => Got::IncRefs(node),
                FromBroker::Acquire(node) => Got::Acquire(node),
                FromBroker::Release(node) => Got::Release(node),
                FromBroker::DecRefs(node) => Got::DecRefs(node),
                FromBroker::SpawnLooper => Got::Spawn,
                FromBroker::DeadBinder { cookie } => Got::DeadBinder(cookie),
                FromBroker::ClearDeathNotificationDone { cookie } => Got::ClearDone(cookie),
                other => panic!("unexpected {other:?}"),
            });
        }
        got
    }

    /// A broker and the count of frames each thread has been sent, which a `wait` reports as read.
    #[derive(Default)]
    pub(super) struct Net {
        pub(super) broker: Broker<D>,
        pub(super) read: IdMap<ThreadId, u64>,
        /// The descriptors written so far: to whom, at which byte of the write, and which.
        pub(super) passed: Vec<(ThreadId, usize, Vec<D>)>,
    }

    impl Net {
        /// What the broker wrote, decoded; every step of every test checks the counts here.
        pub(super) fn seen(&mut self, out: Vec<Action<D>>) -> Vec<(To, Vec<Got>)> {
            self.broker.check();
            out.into_iter()
                .map(|action| match action {
                    Action::ToProcess { process, frames } => {
                        (To::Process(process), decode(&frames))
                    }
                    Action::ToThread {
                        thread,
                        frames,
                        descriptors,
                        descriptors_at,
                    } => {
                        if !descriptors.is_empty() {
                            self.passed.push((thread, descriptors_at, descriptors));
                        }
                        let got = decode(&frames);
                        *self.read.entry(thread).or_default() += got.len() as u64;
                        (To::Thread(thread), got)
                    }
                    Action::CloseThread(thread) => (To::Closed(thread), Vec::new()),
                })
                .collect()
        }

        pub(super) fn join(&mut self, pid: i32, euid: u32, local: bool) -> ProcessId {
            self.join_with(pid, euid, local, 1 << 20)
        }

        /// A process that receives `receive_limit` bytes.
        pub(super) fn join_with(
            &mut self,
            pid: i32,
            euid: u32,
            local: bool,
            receive_limit: u32,
        ) -> ProcessId {
            let process = self.broker.connect(Peer { pid, euid }, local);
            let mut out = Vec::new();
            let hello = ToBroker::Hello {
                version: VERSION,
                receive_limit,
            };
            assert_eq!(
                self.broker.process_frame(process, hello, &mut out),
                Ok(None)
            );
            assert_eq!(
                self.seen(out),
                [(To::Process(process), vec![Got::HelloOk(receive_limit)])]
            );
            process
        }

        /// The context manager: a local process that registered, and one thread of it.
        pub(super) fn manager(&mut self) -> (ProcessId, ThreadId) {
            let process = self.join(1, 0, true);
            assert_eq!(
                self.ask(process, ToBroker::SetContextManager { flags: 0 }),
                [Got::Status(0)]
            );
            (process, self.thread(process))
        }

        pub(super) fn ask(&mut self, process: ProcessId, frame: ToBroker<'_>) -> Vec<Got> {
            let mut out = Vec::new();
            assert_eq!(
                self.broker.process_frame(process, frame, &mut out),
                Ok(None)
            );
            let mut seen = self.seen(out);
            assert_eq!(seen.len(), 1);
            let (to, got) = seen.remove(0);
            assert_eq!(to, To::Process(process));
            got
        }

        pub(super) fn thread(&mut self, process: ProcessId) -> ThreadId {
            let mut out = Vec::new();
            let thread = self
                .broker
                .process_frame(process, ToBroker::AddThread, &mut out)
                .expect("a thread");
            let thread = thread.expect("its id");
            assert_eq!(self.seen(out), [(To::Thread(thread), vec![Got::ThreadOk])]);
            thread
        }

        pub(super) fn send(
            &mut self,
            thread: ThreadId,
            frame: ToBroker<'_>,
        ) -> Vec<(To, Vec<Got>)> {
            self.send_with(thread, frame, Vec::new())
        }

        pub(super) fn send_with(
            &mut self,
            thread: ThreadId,
            frame: ToBroker<'_>,
            descriptors: Vec<D>,
        ) -> Vec<(To, Vec<Got>)> {
            let mut out = Vec::new();
            let taken = self
                .broker
                .thread_frame(thread, frame, descriptors, &mut out);
            assert_eq!(taken, Ok(()));
            self.seen(out)
        }

        pub(super) fn wait(&mut self, thread: ThreadId) -> Vec<(To, Vec<Got>)> {
            let consumed = self.read[&thread];
            self.send(thread, ToBroker::Wait { consumed })
        }

        pub(super) fn call(
            &mut self,
            thread: ThreadId,
            handle: u32,
            code: u32,
            data: &[u8],
        ) -> Vec<(To, Vec<Got>)> {
            let call = Outgoing {
                handle,
                code,
                flags: 0,
                data,
                offsets: Offsets::EMPTY,
                fd_count: 0,
            };
            self.send(thread, ToBroker::Transaction(call))
        }

        pub(super) fn reply(&mut self, thread: ThreadId, data: &[u8]) -> Vec<(To, Vec<Got>)> {
            let reply = Outgoing {
                handle: 0,
                code: 0,
                flags: 0,
                data,
                offsets: Offsets::EMPTY,
                fd_count: 0,
            };
            self.send(thread, ToBroker::Reply(reply))
        }

        pub(super) fn call_with(
            &mut self,
            thread: ThreadId,
            handle: u32,
            code: u32,
            parcel: &Parcel,
        ) -> Vec<(To, Vec<Got>)> {
            let frame = ToBroker::Transaction(parcel.outgoing(handle, code));
            self.send_with(thread, frame, parcel.descriptors())
        }

        pub(super) fn reply_with(
            &mut self,
            thread: ThreadId,
            parcel: &Parcel,
        ) -> Vec<(To, Vec<Got>)> {
            // As the library does for a reply with objects: it waits to be told it was taken.
            let mut reply = parcel.outgoing(0, 0);
            reply.flags |= REPLY_WANTS_COMPLETE;
            self.send_with(thread, ToBroker::Reply(reply), parcel.descriptors())
        }

        /// As the library does: acknowledges each `BR_INCREFS`, `BR_ACQUIRE`; returns each reply.
        pub(super) fn absorb(&mut self, got: &[(To, Vec<Got>)]) {
            for (to, frames) in got {
                let To::Thread(thread) = *to else {
                    continue;
                };
                for frame in frames {
                    let answer = match frame {
                        Got::IncRefs(node) => ToBroker::IncRefsDone(*node),
                        Got::Acquire(node) => ToBroker::AcquireDone(*node),
                        Got::Reply { buffer, .. } => ToBroker::FreeBuffer(*buffer),
                        _ => continue,
                    };
                    self.send(thread, answer);
                }
            }
        }

        /// Publishes `owner`'s object `ptr` to the manager (`serving`), finds it from `to`.
        pub(super) fn introduce(
            &mut self,
            serving: ThreadId,
            owner: ThreadId,
            ptr: u64,
            to: ThreadId,
        ) -> u32 {
            self.wait(serving);
            let published = self.call_with(owner, 0, 1, &Parcel::default().binder(ptr));
            let call = frames_to(&published, serving).pop().expect("a call");
            let kept = call.handle();
            self.send(serving, ToBroker::Acquire(kept));
            self.send(serving, ToBroker::FreeBuffer(call.buffer()));
            let answered = self.reply(serving, b"");
            self.absorb(&answered);

            self.wait(serving);
            let asked = self.call(to, 0, 2, b"");
            let call = frames_to(&asked, serving).pop().expect("a call");
            self.send(serving, ToBroker::FreeBuffer(call.buffer()));
            let answered = self.reply_with(serving, &Parcel::default().handle(kept));
            let reply = frames_to(&answered, to).pop().expect("a reply");
            let handle = reply.handle();
            self.send(to, ToBroker::Acquire(handle));
            self.absorb(&answered);
            // The manager keeps its own count on what it published.
            handle
        }

        pub(super) fn close_thread(&mut self, thread: ThreadId) -> Vec<(To, Vec<Got>)> {
            let mut out = Vec::new();
            self.broker.thread_closed(thread, &mut out);
            self.seen(out)
        }

        pub(super) fn close_process(&mut self, process: ProcessId) -> Vec<(To, Vec<Got>)> {
            let mut out = Vec::new();
            self.broker.process_closed(process, &mut out);
            self.seen(out)
        }

        /// Every call is over and nobody is in the middle of one.
        pub(super) fn assert_at_rest(&self) {
            assert!(
                self.broker.calls.is_empty(),
                "calls left: {:?}",
                self.broker.calls.keys()
            );
            for (thread, state) in &self.broker.threads {
                assert!(
                    state.stack.is_empty(),
                    "{thread:?} still has {:?}",
                    state.stack
                );
                assert!(state.owed.is_empty(), "{thread:?} is owed something");
            }
        }
    }

    /// The frames `got` has for `thread`, in order.
    pub(super) fn frames_to(got: &[(To, Vec<Got>)], thread: ThreadId) -> Vec<Got> {
        let to_thread = |(to, _): &&(To, Vec<Got>)| *to == To::Thread(thread);
        let frames = got.iter().filter(to_thread);
        frames.flat_map(|(_, frames)| frames.clone()).collect()
    }

    fn call_of(got: &[(To, Vec<Got>)]) -> u64 {
        match got {
            [(_, frames)] => match frames.last() {
                Some(Got::Call { buffer, .. }) => *buffer,
                other => panic!("no call in {other:?}"),
            },
            other => panic!("no single delivery in {other:?}"),
        }
    }

    #[test]
    fn a_process_says_hello_first_and_once() {
        let mut broker = Broker::<D>::new();
        let mut out = Vec::new();
        let process = broker.connect(Peer { pid: 7, euid: 1000 }, false);
        assert_eq!(
            broker.process_frame(process, ToBroker::AddThread, &mut out),
            Err(Violation::HelloExpected)
        );
        let old = ToBroker::Hello {
            version: VERSION + 1,
            receive_limit: 0,
        };
        assert_eq!(
            broker.process_frame(process, old, &mut out),
            Err(Violation::Version(VERSION + 1))
        );
        assert!(out.is_empty());

        let hello = ToBroker::Hello {
            version: VERSION,
            receive_limit: u32::MAX,
        };
        assert_eq!(broker.process_frame(process, hello, &mut out), Ok(None));
        assert_eq!(
            decode(match &out[0] {
                Action::ToProcess { frames, .. } => frames,
                other => panic!("{other:?}"),
            }),
            [Got::HelloOk(MAX_RECEIVE_LIMIT)]
        );
        assert_eq!(
            broker.process_frame(process, hello, &mut out),
            Err(Violation::HelloRepeated)
        );

        let small = broker.connect(Peer { pid: 8, euid: 1000 }, false);
        out.clear();
        let hello = ToBroker::Hello {
            version: VERSION,
            receive_limit: 0,
        };
        assert_eq!(broker.process_frame(small, hello, &mut out), Ok(None));
        assert_eq!(
            decode(match &out[0] {
                Action::ToProcess { frames, .. } => frames,
                other => panic!("{other:?}"),
            }),
            [Got::HelloOk(MIN_RECEIVE_LIMIT)]
        );
    }

    #[test]
    fn a_frame_on_the_wrong_kind_of_connection_is_a_violation() {
        let mut net = Net::default();
        let process = net.join(7, 1000, false);
        let thread = net.thread(process);
        let mut out = Vec::new();
        let wait = ToBroker::Wait { consumed: 1 };
        assert_eq!(
            net.broker.process_frame(process, wait, &mut out),
            Err(Violation::WrongConnection)
        );
        assert_eq!(
            net.broker
                .thread_frame(thread, ToBroker::AddThread, Vec::new(), &mut out),
            Err(Violation::WrongConnection)
        );
        assert_eq!(
            net.broker
                .thread_frame(ThreadId(999), wait, Vec::new(), &mut out),
            Err(Violation::UnknownConnection)
        );
        assert_eq!(
            net.broker
                .thread_frame(thread, ToBroker::Wait { consumed: 2 }, Vec::new(), &mut out),
            Err(Violation::WaitAhead {
                consumed: 2,
                sent: 1
            })
        );
        assert!(out.is_empty());
        // What any thread may answer for its process comes on the process's connection too.
        let done = ToBroker::IncRefsDone(Node { ptr: 1, cookie: 2 });
        assert_eq!(net.broker.process_frame(process, done, &mut out), Ok(None));
        let done = ToBroker::AcquireDone(Node { ptr: 1, cookie: 2 });
        assert_eq!(net.broker.process_frame(process, done, &mut out), Ok(None));
    }

    #[test]
    fn only_a_local_process_is_the_context_manager_and_only_one() {
        let mut net = Net::default();
        let outside = net.join(7, 1000, false);
        assert_eq!(
            net.ask(outside, ToBroker::SetContextManager { flags: 0 }),
            [Got::Status(-EPERM)]
        );
        let first = net.join(1, 0, true);
        assert_eq!(
            net.ask(first, ToBroker::SetContextManager { flags: 0 }),
            [Got::Status(0)]
        );
        let second = net.join(2, 0, true);
        assert_eq!(
            net.ask(second, ToBroker::SetContextManager { flags: 0 }),
            [Got::Status(-EBUSY)]
        );
        // The manager has no handle for its own object, and nobody else may ask.
        assert_eq!(
            net.ask(first, ToBroker::NodeInfoForRef { handle: 0 }),
            [Got::NodeInfo(-EINVAL, 0, 0)]
        );
        assert_eq!(
            net.ask(outside, ToBroker::NodeInfoForRef { handle: 0 }),
            [Got::NodeInfo(-EPERM, 0, 0)]
        );

        // The place is free once the manager is gone.
        net.close_process(first);
        assert_eq!(
            net.ask(second, ToBroker::SetContextManager { flags: 0 }),
            [Got::Status(0)]
        );
    }

    /// The whole of a call; the caller is told its call was taken only with the reply.
    #[test]
    fn a_call_goes_to_a_waiting_thread_and_its_reply_comes_back() {
        let mut net = Net::default();
        let (manager, serving) = net.manager();
        let client = net.join(4242, 1000, false);
        let caller = net.thread(client);
        assert_eq!(net.wait(serving), []);

        let delivered = net.call(caller, 0, 3, b"ask");
        let buffer = call_of(&delivered);
        assert_eq!(
            delivered,
            [(
                To::Thread(serving),
                vec![Got::Call {
                    buffer,
                    target: Node { ptr: 0, cookie: 0 },
                    code: 3,
                    pid: 4242,
                    euid: 1000,
                    data: b"ask".to_vec(),
                    offsets: vec![],
                }]
            )]
        );

        let answered = net.reply(serving, b"answer");
        let reply = match &answered[0].1[1] {
            Got::Reply { buffer, .. } => *buffer,
            other => panic!("{other:?}"),
        };
        // Nothing to the replier: the completion of a reply is its own to make.
        assert_eq!(
            answered,
            [(
                To::Thread(caller),
                vec![
                    Got::Complete,
                    Got::Reply {
                        buffer: reply,
                        pid: 0,
                        euid: 0,
                        data: b"answer".to_vec(),
                        offsets: vec![],
                    }
                ]
            )]
        );
        net.assert_at_rest();

        // Each side returns what it was given.
        let held = |process: &ProcessId| -> Vec<u64> {
            net.broker.processes[process]
                .buffers
                .keys()
                .copied()
                .collect()
        };
        assert_eq!(held(&manager), [buffer]);
        // The reply holds no object: it has no number, and its caller returns nothing.
        assert_eq!((reply, held(&client)), (NOTHING_TO_RETURN, vec![]));
        assert_eq!(net.send(serving, ToBroker::FreeBuffer(buffer)), []);
        assert_eq!(
            net.send(caller, ToBroker::FreeBuffer(buffer)),
            [],
            "an unknown buffer is passed over"
        );
        assert!(net.broker.processes[&manager].buffers.is_empty());
    }

    /// A measurement, not a check: what the four frames of a sync call take with no socket.
    #[test]
    #[ignore = "prints a time: cargo test --release -p rsbinder-broker --features broker \
                time_of_a_sync_call -- --ignored --nocapture"]
    fn time_of_a_sync_call_in_the_state_machine() {
        const CALLS: u32 = 500_000;
        fn step(broker: &mut Broker<D>, out: &mut Vec<Action<D>>, to: ThreadId, frame: ToBroker) {
            broker
                .thread_frame(to, frame, Vec::new(), out)
                .expect("taken");
        }
        let mut net = Net::default();
        let (manager, serving) = net.manager();
        let client = net.join(4242, 1000, false);
        let caller = net.thread(client);
        net.wait(serving);
        let (broker, mut out) = (&mut net.broker, Vec::new());
        let parcel = |data| Outgoing {
            handle: 0,
            code: 1,
            flags: 0,
            data,
            offsets: Offsets::EMPTY,
            fd_count: 0,
        };
        let data = [0u8; 64];
        let started = std::time::Instant::now();
        for _ in 0..CALLS {
            step(
                broker,
                &mut out,
                caller,
                ToBroker::Transaction(parcel(&data)),
            );
            let call = broker.last_id;
            step(broker, &mut out, serving, ToBroker::FreeBuffer(call));
            step(broker, &mut out, serving, ToBroker::Reply(parcel(&data)));
            let consumed = broker.threads[&serving].sent;
            step(broker, &mut out, serving, ToBroker::Wait { consumed });
            assert_eq!(out.len(), 2, "a call, and its completion with its reply");
            out.clear();
        }
        let each = started.elapsed() / CALLS;
        println!("a sync call of 64 bytes each way, state machine alone: {each:?}");
        assert!(broker.processes[&manager].buffers.is_empty());
        assert!(broker.processes[&client].buffers.is_empty());
    }

    /// A thread says it waits with its reply; one that then leaves its loop is given nothing.
    #[test]
    fn a_thread_that_left_its_loop_is_given_no_call() {
        let mut net = Net::default();
        let (_manager, serving) = net.manager();
        let client = net.join(4242, 1000, false);
        let caller = net.thread(client);
        assert_eq!(net.wait(serving), []);
        assert_eq!(net.send(serving, ToBroker::ExitLooper), []);
        assert_eq!(net.call(caller, 0, 1, b"kept"), [], "queued, not delivered");
        // The next thread of the process that waits takes it.
        let other = net.thread(_manager);
        let delivered = net.wait(other);
        assert_eq!(delivered[0].0, To::Thread(other));
        assert!(matches!(delivered[0].1[..], [Got::Call { code: 1, .. }]));
    }

    #[test]
    fn calls_queue_in_order_for_the_first_thread_that_waits() {
        let mut net = Net::default();
        let (manager, serving) = net.manager();
        let other = net.thread(manager);
        let client = net.join(4242, 1000, false);
        let (first, second) = (net.thread(client), net.thread(client));

        assert_eq!(net.call(first, 0, 1, b"1"), []);
        assert_eq!(net.call(second, 0, 2, b"2"), []);
        let one = net.wait(serving);
        assert!(
            matches!(&one[..], [(To::Thread(t), got)] if *t == serving && matches!(got[..], [Got::Call { code: 1, .. }]))
        );
        // A thread in the middle of a call is not offered the next one.
        assert_eq!(net.wait(serving), []);
        let two = net.wait(other);
        assert!(
            matches!(&two[..], [(To::Thread(t), got)] if *t == other && matches!(got[..], [Got::Call { code: 2, .. }]))
        );

        net.reply(other, b"");
        net.reply(serving, b"");
        net.assert_at_rest();
    }

    /// The longest-waiting thread gets the call, and no second one until it waits again.
    #[test]
    fn waiting_threads_are_taken_in_the_order_they_began_to_wait() {
        let mut net = Net::default();
        let (manager, a) = net.manager();
        let b = net.thread(manager);
        let client = net.join(4242, 1000, false);
        let (first, second, third) = (net.thread(client), net.thread(client), net.thread(client));
        net.wait(b);
        net.wait(a);

        assert_eq!(net.call(first, 0, 1, b"")[0].0, To::Thread(b));
        assert_eq!(net.call(second, 0, 2, b"")[0].0, To::Thread(a));
        assert_eq!(net.call(third, 0, 3, b""), [], "both threads are busy");

        // `b` answers but does not say it waits: the queued call stays queued.
        net.reply(b, b"");
        assert!(net.broker.processes[&manager].waiting.is_empty());
        let offered = net.wait(b);
        assert!(
            matches!(&offered[..], [(To::Thread(t), got)] if *t == b && matches!(got[..], [Got::Call { code: 3, .. }]))
        );
    }

    /// A `Wait` that crossed a frame the broker sent does not count: that frame is read first.
    #[test]
    fn a_wait_that_crossed_a_frame_does_not_make_the_thread_wait() {
        let mut net = Net::default();
        let (_manager, serving) = net.manager();
        let client = net.join(4242, 1000, false);
        let caller = net.thread(client);

        net.wait(serving);
        net.call(caller, 0, 1, b"");
        net.reply(serving, b"");
        // The thread's `Wait` left before it read the `Complete` the reply drew.
        let stale = net.read[&serving] - 1;
        assert_eq!(net.send(serving, ToBroker::Wait { consumed: stale }), []);
        let again = net.thread(client);
        assert_eq!(net.call(again, 0, 2, b""), [], "nobody waits");
        let offered = net.wait(serving);
        assert!(matches!(&offered[..], [(To::Thread(t), _)] if *t == serving));
    }

    #[test]
    fn a_call_that_cannot_be_taken_is_answered_at_once() {
        let mut net = Net::default();
        let client = net.join(4242, 1000, false);
        let caller = net.thread(client);
        // No context manager: dead. No `Complete` comes first: the call was never taken.
        assert_eq!(
            net.call(caller, 0, 1, b""),
            [(To::Thread(caller), vec![Got::Dead])]
        );
        // A handle the caller has not.
        assert_eq!(
            net.call(caller, 5, 1, b""),
            [(To::Thread(caller), vec![Got::Failed])]
        );

        let (manager, serving) = net.manager();
        // The manager calling itself.
        assert_eq!(
            net.call(serving, 0, 1, b""),
            [(To::Thread(serving), vec![Got::Failed])]
        );
        // More than the target receives.
        let big = vec![0u8; (1 << 20) + 1];
        assert_eq!(
            net.call(caller, 0, 1, &big),
            [(To::Thread(caller), vec![Got::Failed])]
        );
        // A second call from a thread that waits on its first.
        assert_eq!(net.call(caller, 0, 1, b""), []);
        assert_eq!(
            net.call(caller, 0, 2, b""),
            [(To::Thread(caller), vec![Got::Complete, Got::Failed])]
        );

        net.wait(serving);
        net.reply(serving, b"");
        net.close_process(manager);
        assert_eq!(
            net.call(caller, 0, 1, b""),
            [(To::Thread(caller), vec![Got::Dead])]
        );
        net.assert_at_rest();
    }

    #[test]
    fn a_reply_from_a_thread_that_handles_nothing_is_refused() {
        let mut net = Net::default();
        let (_manager, serving) = net.manager();
        assert_eq!(
            net.reply(serving, b""),
            [(To::Thread(serving), vec![Got::Failed])]
        );

        let client = net.join(4242, 1000, false);
        let caller = net.thread(client);
        net.call(caller, 0, 1, b"");
        // The caller answers its own call.
        assert_eq!(
            net.reply(caller, b""),
            [(To::Thread(caller), vec![Got::Complete, Got::Failed])]
        );
    }

    #[test]
    fn a_caller_is_told_when_its_handler_ends() {
        let mut net = Net::default();
        let (manager, serving) = net.manager();
        let client = net.join(4242, 1000, false);
        let (first, second) = (net.thread(client), net.thread(client));
        net.wait(serving);

        // The thread handling the call closes.
        net.call(first, 0, 1, b"");
        assert_eq!(
            net.close_thread(serving),
            [(To::Thread(first), vec![Got::Complete, Got::Dead])]
        );
        net.assert_at_rest();

        // The process ends with one call being handled and one queued.
        let serving = net.thread(manager);
        net.wait(serving);
        net.call(first, 0, 1, b"");
        net.call(second, 0, 2, b"");
        assert_eq!(
            net.close_process(manager),
            [
                (To::Thread(first), vec![Got::Complete, Got::Dead]),
                (To::Closed(serving), vec![]),
                (To::Thread(second), vec![Got::Complete, Got::Dead]),
            ]
        );
        net.assert_at_rest();
        assert!(!net.broker.threads.contains_key(&serving));
    }

    #[test]
    fn a_reply_to_a_caller_that_is_gone_is_taken_and_dropped() {
        let mut net = Net::default();
        let (_manager, serving) = net.manager();
        let client = net.join(4242, 1000, false);
        let caller = net.thread(client);
        net.wait(serving);

        net.call(caller, 0, 1, b"");
        assert_eq!(net.close_thread(caller), []);
        assert_eq!(net.reply(serving, b"late"), []);
        net.assert_at_rest();

        // The same when the whole calling process ends, the call still queued.
        let caller = net.thread(client);
        net.call(caller, 0, 2, b"");
        assert_eq!(net.close_process(client), [(To::Closed(caller), vec![])]);
        // A call whose caller is gone names none, as the driver's `t->from` is cleared.
        let offered = net.wait(serving);
        assert_eq!(offered.len(), 1);
        assert!(
            matches!(
                offered[0].1[..],
                [Got::Call {
                    code: 2,
                    pid: 0,
                    euid: 1000,
                    ..
                }]
            ),
            "{offered:?}"
        );
        assert_eq!(net.reply(serving, b""), []);
        net.assert_at_rest();
    }

    #[test]
    fn a_reply_larger_than_the_caller_receives_fails_the_call() {
        let mut net = Net::default();
        let (_manager, serving) = net.manager();
        let client = net.join(4242, 1000, false);
        let caller = net.thread(client);
        net.wait(serving);
        net.call(caller, 0, 1, b"");
        let big = vec![0u8; (1 << 20) + 1];
        assert_eq!(
            net.reply(serving, &big),
            [(To::Thread(caller), vec![Got::Complete, Got::Failed])]
        );
        net.assert_at_rest();
    }

    /// The driver's "bad target transaction stack"; no rule leads there, so the state is hand-made.
    #[test]
    fn a_reply_to_a_caller_that_waits_on_something_else_is_refused() {
        let mut net = Net::default();
        let (_manager, serving) = net.manager();
        let client = net.join(4242, 1000, false);
        let caller = net.thread(client);
        net.wait(serving);
        let call = call_of(&net.call(caller, 0, 1, b""));
        let state = net.broker.threads.get_mut(&caller).expect("the caller");
        state.stack.push(Entry::Handling(u64::MAX));

        assert_eq!(
            net.reply(serving, b""),
            [(To::Thread(serving), vec![Got::Failed])]
        );
        // The call is off the replier's stack and stays the caller's, as the driver leaves it.
        assert!(net.broker.threads[&serving].stack.is_empty());
        assert!(net.broker.calls.contains_key(&call));
        assert_eq!(
            net.broker.threads[&caller].stack,
            [Entry::Made(call), Entry::Handling(u64::MAX)]
        );
    }

    /// `p` calls `q`, `q` calls `r`, `r` calls back into `q`: on the `q` thread that waits.
    #[test]
    fn a_call_back_into_a_process_runs_on_the_thread_that_waits_for_it() {
        let mut net = Net::default();
        let (_manager, serving) = net.manager();
        let p = net.join(10, 1000, false);
        let q = net.join(20, 1000, false);
        let r = net.join(30, 1000, false);
        let (p1, q1, q2, r1) = (net.thread(p), net.thread(q), net.thread(q), net.thread(r));
        let q_of_p = net.introduce(serving, q1, 0x100, p1);
        let r_of_q = net.introduce(serving, r1, 0x200, q1);
        let q_of_r = net.introduce(serving, q1, 0x100, r1);
        net.wait(q1);
        net.wait(q2);
        net.wait(r1);

        assert_eq!(net.call(p1, q_of_p, 1, b"")[0].0, To::Thread(q1));
        assert_eq!(net.call(q1, r_of_q, 2, b"")[0].0, To::Thread(r1));
        // `q2` waits and is free; the call back still goes to `q1`.
        let back = net.call(r1, q_of_r, 3, b"back");
        assert_eq!(back[0].0, To::Thread(q1));
        assert!(matches!(
            back[0].1[..],
            [
                Got::Complete,
                Got::Call {
                    code: 3,
                    pid: 30,
                    ..
                }
            ]
        ));

        // The chain unwinds from the inside out.
        assert_eq!(net.reply(q1, b"3")[0].0, To::Thread(r1));
        assert_eq!(net.reply(r1, b"2")[0].0, To::Thread(q1));
        assert_eq!(net.reply(q1, b"1")[0].0, To::Thread(p1));
        net.assert_at_rest();

        // A call from outside the chain goes to a free thread as before.
        assert_eq!(net.call(p1, q_of_p, 4, b"")[0].0, To::Thread(q2));
    }

    /// The same chain with the middle thread ending: the failure reaches the first caller left.
    #[test]
    fn a_failure_goes_up_the_chain_to_the_first_caller_still_there() {
        let mut net = Net::default();
        let (_manager, serving) = net.manager();
        let p = net.join(10, 1000, false);
        let q = net.join(20, 1000, false);
        let r = net.join(30, 1000, false);
        let (p1, q1, r1) = (net.thread(p), net.thread(q), net.thread(r));
        let q_of_p = net.introduce(serving, q1, 0x100, p1);
        let r_of_q = net.introduce(serving, r1, 0x200, q1);
        let q_of_r = net.introduce(serving, q1, 0x100, r1);
        net.wait(q1);
        net.wait(r1);
        net.call(p1, q_of_p, 1, b"");
        net.call(q1, r_of_q, 2, b"");
        net.call(r1, q_of_r, 3, b"");

        // `q1` handles 1, waits on 2, handles 3. Its end fails 3, the one on top, to `r1` alone.
        assert_eq!(
            net.close_thread(q1),
            [(To::Thread(r1), vec![Got::Complete, Got::Dead])]
        );
        // `r1` answers 2, whose caller is gone: the failure passes to 1's caller.
        assert_eq!(
            net.reply(r1, b""),
            [(To::Thread(p1), vec![Got::Complete, Got::Dead])]
        );
        net.assert_at_rest();
    }

    /// A oneway call: its sender is told at once, and its receiver has no caller to answer.
    #[test]
    fn a_oneway_call_is_complete_at_once_and_names_no_caller() {
        let mut net = Net::default();
        let (manager, serving) = net.manager();
        let client = net.join(4242, 1000, false);
        let caller = net.thread(client);
        net.wait(serving);

        let sent = net.call_with(caller, 0, 7, &Parcel::default().bytes(b"note").oneway());
        assert_eq!(sent.len(), 2, "{sent:?}");
        assert_eq!(sent[0].0, To::Thread(serving), "the receiver first");
        let call = sent[0].1[0].clone();
        assert!(
            matches!(
                call,
                Got::Call {
                    code: 7,
                    pid: 0,
                    euid: 1000,
                    ..
                }
            ),
            "{call:?}"
        );
        assert_eq!(sent[1], (To::Thread(caller), vec![Got::Complete]));
        net.assert_at_rest();
        // Nothing to answer, and nothing in the way of the thread's next call.
        assert_eq!(
            net.reply(serving, b""),
            [(To::Thread(serving), vec![Got::Failed])]
        );
        net.wait(serving);
        assert_eq!(net.call(caller, 0, 8, b"")[0].0, To::Thread(serving));
        // A thread that waits for an answer may still send one; the first completion is the call's.
        assert_eq!(
            net.call_with(caller, 0, 10, &Parcel::default().oneway()),
            [(To::Thread(caller), vec![Got::Complete, Got::Complete])]
        );
        let answered = net.reply(serving, b"");
        assert!(matches!(
            frames_to(&answered, caller)[..],
            [Got::Reply { .. }]
        ));
        net.absorb(&answered);
        // The parcel is the receiver's to return like any other.
        assert!(net.broker.processes[&manager]
            .buffers
            .contains_key(&call.buffer()));

        // An object in it is told of ahead of the completion. Nobody reads: the call is queued.
        let noted = net.call_with(caller, 0, 9, &Parcel::default().binder(0x100).oneway());
        let told = vec![
            Got::IncRefs(name(0x100)),
            Got::Acquire(name(0x100)),
            Got::Complete,
        ];
        assert_eq!(noted, [(To::Thread(caller), told)]);
    }

    /// Oneway calls to one object go one at a time, the next when the last one's parcel is back.
    #[test]
    fn oneway_calls_to_one_object_go_one_at_a_time() {
        let mut net = Net::default();
        let (_manager, hub) = net.manager();
        let server = net.join(20, 1020, false);
        let client = net.join(30, 1030, false);
        let (first, second) = (net.thread(server), net.thread(server));
        let (caller, other) = (net.thread(client), net.thread(client));
        let one = net.introduce(hub, first, 0x100, caller);
        let two = net.introduce(hub, first, 0x200, caller);
        net.wait(first);
        net.wait(second);

        let note = |code: u8| Parcel::default().bytes(&[code]).oneway();
        let a = net.call_with(caller, one, 1, &note(1));
        assert_eq!(a[0].0, To::Thread(first));
        // `second` waits, and still the next two are kept back.
        for code in [2, 3] {
            assert_eq!(
                net.call_with(caller, one, code.into(), &note(code)),
                [(To::Thread(caller), vec![Got::Complete])]
            );
        }
        // Another object's oneway call, and a call that waits for its answer, go through.
        let elsewhere = net.call_with(caller, two, 4, &note(4));
        assert_eq!(elsewhere[0].0, To::Thread(second));
        net.wait(second);
        assert_eq!(net.call(other, one, 5, b"")[0].0, To::Thread(second));

        // With the first parcel back the second call is due, for whichever thread reads next.
        assert_eq!(
            net.send(first, ToBroker::FreeBuffer(a[0].1[0].buffer())),
            []
        );
        let b = net.wait(first);
        assert!(
            matches!(
                b[0].1[..],
                [Got::Call {
                    code: 2,
                    pid: 0,
                    ..
                }]
            ),
            "{b:?}"
        );
        // Read again before returning it: the third still waits.
        assert_eq!(net.wait(first), []);
        let c = net.send(second, ToBroker::FreeBuffer(b[0].1[0].buffer()));
        assert!(
            matches!(&c[..], [(To::Thread(t), got)] if *t == first && matches!(got[..], [Got::Call { code: 3, .. }])),
            "{c:?}"
        );
        // The last one back, the object is free for the next at once.
        net.send(first, ToBroker::FreeBuffer(c[0].1[0].buffer()));
        net.wait(first);
        assert_eq!(
            net.call_with(caller, one, 6, &note(6))[0].0,
            To::Thread(first)
        );
    }

    /// A process that ends with oneway calls delivered, queued and kept back: nobody is told.
    #[test]
    fn oneway_calls_end_with_their_target_and_tell_nobody() {
        let mut net = Net::default();
        let (_manager, hub) = net.manager();
        let server = net.join(20, 1020, false);
        let client = net.join(30, 1030, false);
        let (serving, caller) = (net.thread(server), net.thread(client));
        let one = net.introduce(hub, serving, 0x100, caller);
        let two = net.introduce(hub, serving, 0x200, caller);
        net.wait(serving);
        let note = Parcel::default().binder(0x900).oneway();
        net.call_with(caller, one, 1, &note);
        net.call_with(caller, one, 2, &note);
        net.call_with(caller, two, 3, &note);
        assert_eq!(net.broker.calls.len(), 2, "one kept back, one queued");

        assert_eq!(net.close_process(server), [(To::Closed(serving), vec![])]);
        assert!(net.broker.calls.is_empty());
        net.assert_at_rest();
    }

    /// A parcel takes room from when it is taken until it is returned; oneway calls have half.
    #[test]
    fn parcels_take_room_until_they_are_returned() {
        let mut net = Net::default();
        let (_manager, hub) = net.manager();
        let small = net.join_with(20, 1020, false, 4096);
        let client = net.join(30, 1030, false);
        let serving = net.thread(small);
        let threads: Vec<ThreadId> = (0..6).map(|_| net.thread(client)).collect();
        let handle = net.introduce(hub, serving, 0x100, threads[0]);
        let used = |net: &Net| {
            let state = &net.broker.processes[&small];
            (state.used, state.used_oneway)
        };
        assert_eq!(used(&net), (0, 0));

        // Nobody reads: three calls of a kilobyte wait, and count.
        let kilobyte = Parcel::default().bytes(&[0; 1024]);
        for thread in &threads[..3] {
            assert_eq!(net.call_with(*thread, handle, 1, &kilobyte), []);
        }
        assert_eq!(used(&net), (3072, 0));
        // Oneway calls have 2048 bytes: one more kilobyte fits them and fills the whole.
        let note = kilobyte.clone().oneway();
        assert_eq!(
            net.call_with(threads[3], handle, 2, &note),
            [(To::Thread(threads[3]), vec![Got::Complete])]
        );
        assert_eq!(used(&net), (4096, 1024));
        for full in [&note, &kilobyte, &Parcel::default()] {
            assert_eq!(
                net.call_with(threads[4], handle, 3, full),
                [(To::Thread(threads[4]), vec![Got::Failed])]
            );
        }

        // A parcel delivered still counts; returned, it makes room.
        let first = net.wait(serving);
        assert_eq!(used(&net), (4096, 1024));
        net.send(serving, ToBroker::FreeBuffer(first[0].1[0].buffer()));
        assert_eq!(used(&net), (3072, 1024));
        // For a oneway call of a kilobyte, which fills its half: a second does not fit there.
        assert_eq!(
            net.call_with(threads[4], handle, 4, &note)[0].1,
            [Got::Complete]
        );
        assert_eq!(used(&net), (4096, 2048));
        net.reply(serving, b"");
        for thread in [threads[1], threads[2]] {
            let next = net.wait(serving);
            assert!(matches!(next[0].1[..], [Got::Call { code: 1, .. }]));
            net.send(serving, ToBroker::FreeBuffer(next[0].1[0].buffer()));
            net.reply(serving, b"");
            let _ = thread;
        }
        assert_eq!(used(&net), (2048, 2048));
        assert_eq!(
            net.call_with(threads[5], handle, 5, &note),
            [(To::Thread(threads[5]), vec![Got::Failed])],
            "half the room is free, and none of the oneway half"
        );
        // An empty parcel takes 8 bytes, and one of 9 bytes 16, as the driver sizes them.
        assert_eq!(net.call(threads[5], handle, 6, b""), []);
        assert_eq!(used(&net), (2056, 2048));
        net.close_thread(threads[5]);
        let nine = net.thread(client);
        assert_eq!(net.call(nine, handle, 7, &[0; 9]), []);
        assert_eq!(used(&net), (2072, 2048));

        // A reply without objects has to fit its caller, and once delivered holds no room.
        let tight = net.join_with(40, 1040, false, 4096);
        let asking = net.thread(tight);
        net.wait(hub);
        net.call(asking, 0, 1, b"");
        let answered = net.reply(hub, &[0; 4096]);
        assert!(matches!(
            frames_to(&answered, asking)[..],
            [
                Got::Complete,
                Got::Reply {
                    buffer: NOTHING_TO_RETURN,
                    ..
                }
            ]
        ));
        assert_eq!(net.broker.processes[&tight].used, 0);
        net.wait(hub);
        net.call(asking, 0, 2, b"");
        assert_eq!(
            frames_to(&net.reply(hub, &[0; 4097]), asking),
            [Got::Complete, Got::Failed],
            "larger than its caller receives"
        );
        // One with an object is held, and counts, until its caller returns it.
        net.wait(hub);
        net.call(asking, 0, 3, b"");
        let answered = net.reply_with(hub, &Parcel::default().binder(0x700));
        let reply = frames_to(&answered, asking).pop().expect("a reply");
        assert_ne!(reply.buffer(), NOTHING_TO_RETURN);
        let counted = net.broker.processes[&tight].used;
        assert!(counted > 0);
        net.wait(hub);
        net.call(asking, 0, 4, b"");
        assert_eq!(
            frames_to(&net.reply(hub, &[0; 4096]), asking),
            [Got::Complete, Got::Failed],
            "the reply with the object was not returned"
        );
        net.send(asking, ToBroker::FreeBuffer(reply.buffer()));
        assert_eq!(net.broker.processes[&tight].used, 0);
    }

    /// Descriptors go with their parcel, at its frame's first byte, to a target that accepts them.
    #[test]
    fn descriptors_go_with_their_parcel() {
        let mut net = Net::default();
        let (_manager, hub) = net.manager();
        let server = net.join(20, 1020, false);
        let client = net.join(30, 1030, false);
        let (serving, caller) = (net.thread(server), net.thread(client));
        // `FLAGS` has `FLAT_BINDER_FLAG_ACCEPTS_FDS`; the manager's object was registered without.
        let handle = net.introduce(hub, serving, 0x100, caller);

        // Queued while nobody reads, and handed over with the call.
        let two = Parcel::default().bytes(b"head").fd().bytes(b"mid!").fd();
        assert_eq!(
            net.call_with(caller, handle, 1, &two.clone().accepting()),
            []
        );
        assert_eq!(net.passed, []);
        let delivered = net.wait(serving);
        assert_eq!(delivered[0].1[0].objects(), [Object::Fd, Object::Fd]);
        assert_eq!(net.passed, [(serving, 0, vec![40, 41])]);

        // In a reply, after the completion that goes out with it.
        let answered = net.reply_with(serving, &Parcel::default().fd());
        assert!(matches!(
            frames_to(&answered, caller)[..],
            [Got::Complete, Got::Reply { .. }]
        ));
        assert_eq!(net.passed[1], (caller, HEADER_LEN, vec![40]));

        // A call that did not say it accepts them gets no reply with one.
        net.wait(serving);
        net.call(caller, handle, 2, b"");
        assert_eq!(
            net.reply_with(serving, &Parcel::default().fd()),
            [
                (To::Thread(serving), vec![Got::Complete]),
                (To::Thread(caller), vec![Got::Complete, Got::Failed])
            ]
        );
        // Nor does an object take them that was sent without the flag.
        net.wait(hub);
        assert_eq!(
            net.call_with(caller, 0, 3, &two),
            [(To::Thread(caller), vec![Got::Failed])]
        );
        assert_eq!(net.passed.len(), 2, "what was refused went nowhere");
        net.assert_at_rest();
    }

    /// A frame's descriptors are one for each descriptor object it lists, or the frame is no frame.
    #[test]
    fn descriptors_that_do_not_match_their_objects_are_a_violation() {
        let mut net = Net::default();
        let (_manager, hub) = net.manager();
        let server = net.join(20, 1020, false);
        let client = net.join(30, 1030, false);
        let (serving, caller) = (net.thread(server), net.thread(client));
        let handle = net.introduce(hub, serving, 0x100, caller);
        let nodes = net.broker.nodes.len();
        // A local object ahead of the descriptor: what it took is given back.
        let one = Parcel::default().binder(0x700).fd();
        let mut out = Vec::new();
        let mut send = |parcel: Outgoing<'_>, descriptors: Vec<D>| {
            let frame = ToBroker::Transaction(parcel);
            let taken = net
                .broker
                .thread_frame(caller, frame, descriptors, &mut out);
            net.broker.check();
            taken
        };
        let mismatch = |objects, sent| Err(Violation::Descriptors { objects, sent });
        assert_eq!(send(one.outgoing(handle, 1), vec![]), mismatch(1, 0));
        assert_eq!(send(one.outgoing(handle, 1), vec![7, 8]), mismatch(1, 2));
        let none = Parcel::default();
        assert_eq!(send(none.outgoing(handle, 1), vec![7]), mismatch(0, 1));
        // The header's count is the third that has to agree.
        let mut counted = one.outgoing(handle, 1);
        counted.fd_count = 2;
        assert_eq!(send(counted, vec![7]), mismatch(1, 1));
        assert_eq!(out, []);
        assert_eq!(net.broker.nodes.len(), nodes);
        assert!(net.broker.calls.is_empty());
    }

    /// A reply whose descriptors do not match is a violation, and its caller is still answered.
    #[test]
    fn a_reply_with_descriptors_that_do_not_match_ends_its_call() {
        let mut net = Net::default();
        let (_manager, hub) = net.manager();
        let client = net.join(30, 1030, false);
        let caller = net.thread(client);
        net.wait(hub);
        let asked = net.call(caller, 0, 1, b"");
        let call = frames_to(&asked, hub).pop().expect("a call");
        net.send(hub, ToBroker::FreeBuffer(call.buffer()));
        let empty = Parcel::default();
        let reply = ToBroker::Reply(empty.outgoing(0, 0));
        let mut out = Vec::new();
        let taken = net.broker.thread_frame(hub, reply, vec![7], &mut out);
        let mismatch = Violation::Descriptors {
            objects: 0,
            sent: 1,
        };
        assert_eq!(taken, Err(mismatch));
        net.broker.check();
        // The server closes a thread that broke the protocol.
        net.broker.thread_closed(hub, &mut out);
        let got = net.seen(out);
        assert_eq!(frames_to(&got, caller).last(), Some(&Got::Dead), "{got:?}");
        net.assert_at_rest();
    }

    /// A thread asked for whose connection was lost on its way is asked for again.
    #[test]
    fn a_thread_asked_for_that_was_lost_on_its_way_is_asked_for_again() {
        let mut net = Net::default();
        let (manager, first) = net.manager();
        let client = net.join(4242, 1000, false);
        let caller = net.thread(client);
        let (mut out, allow) = (Vec::new(), ToBroker::SetMaxThreads(2));
        assert_eq!(net.broker.process_frame(manager, allow, &mut out), Ok(None));
        net.send(first, ToBroker::EnterLooper);
        let asks = |net: &mut Net| {
            net.wait(first);
            let asked = net.call(caller, 0, 1, b"")[0].1.contains(&Got::Spawn);
            net.reply(first, b"");
            asked
        };
        assert!(asks(&mut net));
        assert!(!asks(&mut net), "one request is out");
        net.broker.thread_lost(manager);
        assert!(asks(&mut net));
    }

    /// A looper given work that leaves nobody waiting is asked for a thread: one request at a time.
    #[test]
    fn a_process_is_asked_for_a_thread_when_none_is_left_waiting() {
        let mut net = Net::default();
        let (manager, first) = net.manager();
        let client = net.join(4242, 1000, false);
        let callers: Vec<ThreadId> = (0..5).map(|_| net.thread(client)).collect();
        let allow = |net: &mut Net, max: u32| {
            let mut out = Vec::new();
            let set = ToBroker::SetMaxThreads(max);
            assert_eq!(net.broker.process_frame(manager, set, &mut out), Ok(None));
            assert_eq!(out, []);
        };
        let frames = |got: Vec<(To, Vec<Got>)>| -> Vec<Got> {
            let kind = |frame: &Got| match frame {
                Got::Call { .. } => Got::Complete,
                other => other.clone(),
            };
            got[0].1.iter().map(kind).collect()
        };
        let (call, spawn) = (|| Got::Complete, || Got::Spawn);

        // No thread was allowed, and the thread is no looper: no request.
        net.wait(first);
        assert_eq!(frames(net.call(callers[0], 0, 1, b"")), [call()]);
        net.reply(first, b"");
        allow(&mut net, 2);
        net.wait(first);
        assert_eq!(frames(net.call(callers[0], 0, 1, b"")), [call()]);
        net.reply(first, b"");

        // A looper, with nobody else waiting: asked ahead of the work, and once.
        net.send(first, ToBroker::EnterLooper);
        net.wait(first);
        assert_eq!(frames(net.call(callers[0], 0, 1, b"")), [spawn(), call()]);
        let answered = net.reply(first, b"");
        assert_eq!(frames_to(&answered, first), [], "one request is out");
        // The thread asked for registers; with it waiting too, nobody is asked.
        let second = net.thread(manager);
        net.send(second, ToBroker::RegisterLooper);
        net.wait(second);
        net.wait(first);
        assert_eq!(frames(net.call(callers[0], 0, 1, b"")), [call()]);
        // The last one waiting is taken: one more, the second of the two allowed.
        assert_eq!(frames(net.call(callers[1], 0, 1, b"")), [spawn(), call()]);
        let third = net.thread(manager);
        net.send(third, ToBroker::RegisterLooper);
        // Both allowed threads have started: no more, however busy.
        net.wait(third);
        assert_eq!(frames(net.call(callers[2], 0, 1, b"")), [call()]);
        let state = &net.broker.processes[&manager];
        assert_eq!((state.requested, state.started), (0, 2));

        // A thread that registers unasked is a looper, and counts for nothing.
        let fourth = net.thread(manager);
        net.send(fourth, ToBroker::RegisterLooper);
        assert_eq!(net.broker.processes[&manager].started, 2);
        allow(&mut net, 3);
        net.wait(fourth);
        assert_eq!(frames(net.call(callers[3], 0, 1, b"")), [spawn(), call()]);
        // A reply ends a read like any other: a looper that called is asked too.
        let mut out = Vec::new();
        let set = ToBroker::SetMaxThreads(8);
        assert_eq!(net.broker.process_frame(client, set, &mut out), Ok(None));
        net.send(callers[4], ToBroker::EnterLooper);
        let fifth = net.thread(manager);
        net.wait(fifth);
        assert_eq!(frames(net.call(callers[4], 0, 1, b"")), [call()]);
        let answered = net.reply(fifth, b"");
        assert!(
            matches!(
                frames_to(&answered, callers[4])[..],
                [Got::Spawn, Got::Complete, Got::Reply { .. }]
            ),
            "{answered:?}"
        );
    }
}
