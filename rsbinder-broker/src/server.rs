// Copyright 2026 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The broker on its sockets: [`Server`] reads and writes the frames of its
//! connections and passes what happens to a [`Broker`].
//!
//! A `Server` is one I/O thread's part of it, driven by that thread with one
//! [`turn`](Server::turn) after another. [`Server::new`] makes the first and
//! [`another`](Server::another) one more for another thread; all of them
//! share one broker. A turn waits (`epoll`, `kqueue` or `poll`, as the
//! system has: what a wait costs is what is ready, not how many connections
//! there are, where the first two are) for one of its own connections
//! to become readable or writable, reads what there is, gives the broker
//! each frame, and writes what the broker answers. Nothing in a turn waits
//! for one peer:
//!
//! * Every read and write is without waiting. What a socket has no room
//!   for stays in the connection's queue until the system says it has.
//! * A connection is read once a turn and has at most [`FRAMES_A_TURN`] of
//!   its frames handled; the rest wait for the next turn, which then does
//!   not sleep. A process that sends without pause delays the others by
//!   that much and no more.
//! * A connection whose queue of unwritten bytes passes [`QUEUE_LIMIT`] is
//!   closed. What a process can be sent without having asked for it is
//!   bounded by the room it receives into; past that, the queue grows only
//!   by answers to frames the peer keeps sending while it does not read.
//!
//! A connection that ends, fails, sends bytes that are no frame or breaks
//! the protocol is closed and reported to the broker as the end of its
//! thread or process.
//!
//! A thread's connection that breaks the protocol, whose write fails or
//! whose queue passes the limit is closed to writes only. Its queue is
//! dropped, the broker lets go of the thread at once, and the connection is
//! read on to its end ([`Broker::orphan_frame`]): of what the thread sent,
//! before it saw the close and after, a buffer returned, a reference count
//! or a death notification is its process's, as on the process's
//! connection, and the rest was for the thread and is dropped. So none of
//! the process's commands goes with the thread, and none is taken twice: a
//! write to the connection goes through, and the thread sees the close at
//! its next read. One whose bytes are no frame or whose read fails cannot be
//! read on, and is closed whole; so is every connection of a process's
//! threads, read on or not, when the process's own connection ends.
//!
//! A process's connection comes from a listening socket
//! ([`listen`](Server::listen)) or is handed over ([`adopt`](Server::adopt)),
//! which is how the process the broker runs in connects, and the only way
//! to a connection that may become the context manager. A thread's
//! connection is the descriptor that comes with
//! [`ToBroker::AddThread`].
//!
//! # More than one I/O thread
//!
//! The system calls and the frames' encoding are most of what a call costs
//! the broker, and they are a connection's own; what the broker decides is
//! not. So the I/O is spread and the deciding is not:
//!
//! * The broker and the table of connections are behind one lock. A thread
//!   holds it while the broker takes the frames it read from one
//!   connection, and never across a system call that can wait.
//! * Each connection is read by one I/O thread, the one it was given to
//!   when it was made, so its frames reach the broker in the order they
//!   were sent.
//! * What the broker answers goes into the queues of the connections it is
//!   for while that lock is still held, so each queue has the frames in the
//!   order the broker decided them. Any thread then writes a queue, front
//!   first, under the queue's own lock: the order on the socket is the
//!   queue's.
//! * A thread that leaves something for another (a new connection, a queue
//!   the socket had no room for, a connection closed) wakes it through a
//!   socket the other waits on with its connections.

mod outbox;
mod wait;

use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::time::{Duration, Instant};

use rustix::io::Errno;

use self::outbox::{Closed, Post, SendQueue};
use self::wait::{Ready, Wait, Waiter};
use crate::broker::ids::IdMap;
use crate::broker::{Action, Broker, Peer, ProcessId, ThreadId, Violation};
use crate::socket::{peer_gone, send, Frame, Inbox, StreamError};
use crate::wire::{ToBroker, MAX_RECEIVE_LIMIT};

/// The frames of one connection handled in one turn.
pub const FRAMES_A_TURN: usize = 64;

/// The unwritten bytes a connection may have queued: the largest room a
/// process receives into, and as much again as a socket buffer holds for
/// the frames that are no parcel.
pub const QUEUE_LIMIT: usize = MAX_RECEIVE_LIMIT as usize + 256 * 1024;

/// Reads who is at the other end of an accepted connection.
pub type Credentials = fn(&UnixStream) -> io::Result<Peer>;

pub use crate::peer::{peer_credentials, this_process};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Key {
    Process(ProcessId),
    Thread(ThreadId),
}

/// What another thread leaves an I/O thread to do about one of the connections it reads.
enum Left {
    /// A new connection, to read from here on.
    Given(Key, Arc<Link>),
    /// It is off the table: to be let go of.
    Closed(Key),
    /// It is off the table and closed to writes: to read to its end, room no longer waited for.
    Drain(Key),
    /// Its socket had no room for what was queued: to wait for room.
    Stalled(Key),
}

/// How a connection that is not kept ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ending {
    /// Closed, as nothing more can or need be read of it.
    Close,
    /// A thread's is drained ([`State::drain_link`]); a process's is closed.
    Drain,
}

/// What other threads leave for one I/O thread, and how they wake it.
struct Mailbox {
    /// The end written to; the thread waits on the other.
    wake: UnixStream,
    post: Post<Left>,
}

impl Mailbox {
    /// Leaves `left` and ends the thread's wait.
    fn leave(&self, left: Left) {
        // No room is bytes unread already: the thread wakes for those.
        self.post.leave(left, || drop((&self.wake).write(&[0])));
    }
}

/// A connection as every I/O thread sees it: where to write, and who reads.
struct Link {
    stream: UnixStream,
    out: SendQueue,
    /// Off the table of connections; its reader drops it at its next turn.
    closed: Closed,
    /// The I/O thread that reads it.
    owner: Arc<Mailbox>,
    /// Set with `closed` under the broker's lock: read to its end, its frames this process's.
    drains: OnceLock<ProcessId>,
}

impl Link {
    /// Writes what the socket takes, for the thread whose mailbox is `from`; `false` is to close.
    fn flush(&self, key: Key, from: &Arc<Mailbox>) -> bool {
        let write = |bytes: &[u8], with: &[BorrowedFd<'_>]| send(&self.stream, bytes, with, false);
        let flushed = self.out.flush(QUEUE_LIMIT, write);
        // Its reader is the one that waits for room; a thread that is the reader looks itself.
        if flushed.stalled && !Arc::ptr_eq(&self.owner, from) {
            self.owner.leave(Left::Stalled(key));
        }
        match &flushed.failed {
            Some(error) if peer_gone(error) => log::debug!("broker: {key:?} is gone: {error}"),
            Some(error) => log::warn!("broker: closing {key:?}: a write failed: {error}"),
            None if !flushed.alive => {
                log::warn!("broker: closing {key:?}: more than {QUEUE_LIMIT} bytes wait for it");
            }
            None => {}
        }
        flushed.alive
    }
}

/// The listener's rest when out of descriptors: ten tries a second, at most this on a connect.
const LISTEN_REST: Duration = Duration::from_millis(100);

/// An accept that failed for want of a descriptor or memory: it fails again until some is freed.
fn short_of_descriptors(error: &io::Error) -> bool {
    let short = [Errno::MFILE, Errno::NFILE, Errno::NOBUFS, Errno::NOMEM];
    Errno::from_io_error(error).is_some_and(|errno| short.contains(&errno))
}

/// What the one lock guards: the broker, the connections it may write to, and their readers.
struct State {
    broker: Broker<OwnedFd>,
    links: IdMap<Key, Arc<Link>>,
    /// Thread connections read to their end, by process: closed whole when the process ends.
    draining: IdMap<ProcessId, Vec<Weak<Link>>>,
    /// One for each I/O thread.
    mailboxes: Vec<Arc<Mailbox>>,
}

impl State {
    /// Takes `key` off the table and closes its socket; `None` if it was off already.
    fn drop_link(&mut self, key: Key) -> Option<Arc<Link>> {
        let link = self.links.remove(&key)?;
        link.closed.set();
        // The peer learns now; the descriptor itself goes when its reader lets go of it.
        let _ = link.stream.shutdown(Shutdown::Both);
        link.owner.leave(Left::Closed(key));
        Some(link)
    }

    /// As `drop_link` for the thread `key`, its socket closed to writes only: read on to its end.
    fn drain_link(&mut self, key: Key) -> Option<Arc<Link>> {
        let process = match key {
            Key::Thread(thread) => self.broker.process_of(thread),
            Key::Process(_) => None,
        };
        let Some(process) = process else {
            return self.drop_link(key);
        };
        let link = self.links.remove(&key)?;
        let _ = link.drains.set(process);
        link.closed.set();
        // Nothing more is written to it: what waits, descriptors and all, goes now.
        link.out.lock().discard();
        let _ = link.stream.shutdown(Shutdown::Write);
        let draining = self.draining.entry(process).or_default();
        // One whose reader let go of it is gone: only those still read are kept.
        draining.retain(|other| other.strong_count() > 0);
        draining.push(Arc::downgrade(&link));
        link.owner.leave(Left::Drain(key));
        Some(link)
    }

    /// Closes whole the connections of `process`'s threads still read to their end.
    fn end_drains(&mut self, process: ProcessId) {
        for link in self.draining.remove(&process).into_iter().flatten() {
            if let Some(link) = link.upgrade() {
                // Its reader comes to the end at its next read, and lets go of it.
                let _ = link.stream.shutdown(Shutdown::Both);
            }
        }
    }
}

struct Shared {
    state: Mutex<State>,
    credentials: Credentials,
    /// How many connections were given out: the next goes to this many modulo the threads.
    given: AtomicUsize,
    /// In tests, connections whose next read finds the system out of descriptor numbers.
    #[cfg(test)]
    starved: Mutex<Vec<Key>>,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("broker state lock poisoned")
    }

    /// Puts `stream` on the table as `key`'s connection and gives it to an I/O thread to read.
    fn attach(&self, state: &mut State, key: Key, stream: UnixStream) {
        let at = self.given.fetch_add(1, Ordering::Relaxed) % state.mailboxes.len().max(1);
        let owner = Arc::clone(&state.mailboxes[at]);
        let link = Arc::new(Link {
            stream,
            out: SendQueue::new(),
            closed: Closed::new(),
            owner: Arc::clone(&owner),
            drains: OnceLock::new(),
        });
        state.links.insert(key, Arc::clone(&link));
        owner.leave(Left::Given(key, link));
    }

    /// Queues what the broker answered, in its order, and notes in `work` what is to be written.
    fn queue(&self, state: &mut State, out: Vec<Action<OwnedFd>>, work: &mut Work) {
        for action in out {
            let (key, frames, descriptors, at) = match action {
                Action::ToProcess { process, frames } => {
                    (Key::Process(process), frames, Vec::new(), 0)
                }
                Action::ToThread {
                    thread,
                    frames,
                    descriptors,
                    descriptors_at,
                } => (Key::Thread(thread), frames, descriptors, descriptors_at),
                Action::CloseThread(thread) => {
                    state.drop_link(Key::Thread(thread));
                    continue;
                }
            };
            let Some(link) = state.links.get(&key) else {
                continue;
            };
            let mut outbox = link.out.lock();
            // Descriptors go with the first byte of their frame: a write that starts there.
            let mut frames = frames;
            if !descriptors.is_empty() && at > 0 {
                let with = frames.split_off(at.min(frames.len()));
                outbox.queue(frames, Vec::new());
                frames = with;
            }
            outbox.queue(frames, descriptors);
            drop(outbox);
            work.touch(key, link);
        }
    }
}

/// What a turn has left to do once the broker's lock is let go.
#[derive(Default)]
struct Work {
    /// Connections with something queued, to be written once each.
    touched: Vec<(Key, Arc<Link>)>,
    /// Connections to close or drain and report to the broker, and drained ones at their end.
    ended: Vec<(Key, Ending)>,
}

impl Work {
    fn touch(&mut self, key: Key, link: &Arc<Link>) {
        if !self.touched.iter().any(|(other, _)| *other == key) {
            self.touched.push((key, Arc::clone(link)));
        }
    }
}

/// A connection as the I/O thread that reads it holds it.
struct Reader {
    link: Arc<Link>,
    inbox: Inbox,
    /// Frames were left in `inbox` by the turn's limit.
    backlog: bool,
    /// What the waiter reports it as.
    token: usize,
    /// The waiter was asked for room to write to it.
    wants_room: bool,
}

/// What the waiter reports the socket this thread is woken through as.
const WAKE: usize = 0;
/// And the listening socket; connections have the numbers from here up.
const LISTEN: usize = 1;

/// One I/O thread's part of a broker on its sockets. See the [module](self).
pub struct Server {
    shared: Arc<Shared>,
    mailbox: Arc<Mailbox>,
    /// What this thread sleeps on: `wakes`, `listener` and `mine`'s sockets; dropped before them.
    waiter: Waiter,
    /// The end of the mailbox's socket that is read.
    wakes: UnixStream,
    listener: Option<UnixListener>,
    /// The listener is out of `waiter` until then: the system had no descriptor for a connection.
    resting: Option<Instant>,
    /// The want of descriptors was logged, and no connection was accepted since.
    short_logged: bool,
    /// In tests, every accept finds the system out of descriptor numbers.
    #[cfg(test)]
    accept_short: bool,
    /// In tests, how many times the listener was asked for a connection.
    #[cfg(test)]
    accept_tries: usize,
    /// The connections this thread reads.
    mine: IdMap<Key, Reader>,
    /// Which connection the waiter means by a number.
    tokens: IdMap<usize, Key>,
    /// The number the last connection got.
    last_token: usize,
    /// The connections whose `backlog` is set: nothing else is looked at for them.
    backlog: Vec<Key>,
    /// Kept between turns for its room.
    ready: Vec<Ready>,
}

impl Server {
    /// A server nobody is connected to, for one I/O thread. `credentials` is
    /// asked about each connection a listening socket accepts.
    ///
    /// # Errors
    ///
    /// Whatever making the socket the thread is woken through returns.
    pub fn new(credentials: Credentials) -> io::Result<Self> {
        let state = State {
            broker: Broker::new(),
            links: IdMap::default(),
            draining: IdMap::default(),
            mailboxes: Vec::new(),
        };
        let shared = Arc::new(Shared {
            state: Mutex::new(state),
            credentials,
            given: AtomicUsize::new(0),
            #[cfg(test)]
            starved: Mutex::new(Vec::new()),
        });
        Self::on(shared)
    }

    /// One more I/O thread's part of the same broker. Connections made from
    /// here on are spread over all of them, in turn; those made before stay
    /// where they are.
    ///
    /// Each `Server` is to be driven: a connection is read by one of them
    /// and no other.
    ///
    /// # Errors
    ///
    /// As [`new`](Self::new).
    pub fn another(&self) -> io::Result<Self> {
        Self::on(Arc::clone(&self.shared))
    }

    fn on(shared: Arc<Shared>) -> io::Result<Self> {
        let (wake, wakes) = UnixStream::pair()?;
        wake.set_nonblocking(true)?;
        wakes.set_nonblocking(true)?;
        let mailbox = Arc::new(Mailbox {
            wake,
            post: Post::new(),
        });
        shared.state().mailboxes.push(Arc::clone(&mailbox));
        let mut waiter = Waiter::new()?;
        waiter.add(wakes.as_fd(), WAKE)?;
        Ok(Server {
            shared,
            mailbox,
            waiter,
            wakes,
            listener: None,
            resting: None,
            short_logged: false,
            #[cfg(test)]
            accept_short: false,
            #[cfg(test)]
            accept_tries: 0,
            mine: IdMap::default(),
            tokens: IdMap::default(),
            last_token: LISTEN,
            backlog: Vec::new(),
            ready: Vec::new(),
        })
    }

    /// Accepts processes on `listener` from the next turn on, in place of one given before.
    ///
    /// # Errors
    ///
    /// The socket's, on being made not to wait, and the system's on taking it to wait on. The
    /// listener given before stays in either case, and is waited on from the next turn.
    pub fn listen(&mut self, listener: UnixListener) -> io::Result<()> {
        listener.set_nonblocking(true)?;
        // One given before leaves the wait before it closes, unless it rests out of it.
        let rested = self.resting.take();
        if let (Some(old), None) = (&self.listener, rested) {
            let _ = self.waiter.remove(old.as_fd(), LISTEN, false);
        }
        if let Err(error) = self.waiter.add(listener.as_fd(), LISTEN) {
            // The one given before is kept, out of the wait: as one that rests, it is put back.
            if self.listener.is_some() {
                self.resting = Some(rested.unwrap_or_else(Instant::now));
            }
            return Err(error);
        }
        self.listener = Some(listener);
        Ok(())
    }

    /// Takes `stream` as the connection of a process whose credentials the
    /// caller vouches for. `local` is for a connection from the broker's own
    /// process, the only kind that may become the context manager.
    pub fn adopt(&mut self, stream: UnixStream, peer: Peer, local: bool) -> ProcessId {
        let mut state = self.shared.state();
        let process = state.broker.connect(peer, local);
        self.shared
            .attach(&mut state, Key::Process(process), stream);
        process
    }

    /// How many connections there are, of processes and of threads, on every I/O thread.
    pub fn connections(&self) -> usize {
        self.shared.state().links.len()
    }

    /// Waits up to `timeout`, or without limit, for something to do, and does it.
    ///
    /// # Errors
    ///
    /// The wait's own failure. A connection's failure closes that connection.
    pub fn turn(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        let mut work = Work::default();
        self.take_left(&mut work);
        self.wake_listener();
        // Frames left over are handled without a wait, and before more is read of their connection.
        let timeout = if self.backlog.is_empty() {
            timeout
        } else {
            Some(Duration::ZERO)
        };
        let timeout = match self.resting {
            Some(until) => {
                let rest = until.saturating_duration_since(Instant::now());
                Some(timeout.map_or(rest, |timeout| timeout.min(rest)))
            }
            None => timeout,
        };
        let mut ready = std::mem::take(&mut self.ready);
        ready.clear();
        let waited = self.waiter.wait(timeout, &mut ready);
        // The connections to hand frames on for, and whether to read each first.
        let mut due: Vec<(Key, bool)> = std::mem::take(&mut self.backlog)
            .into_iter()
            .map(|key| (key, false))
            .collect();
        for event in &ready {
            match event.token {
                // The next turn looks at what was left here: both come before it.
                WAKE => self.mailbox.post.hear(|| {
                    let mut bytes = [0u8; 64];
                    while matches!((&self.wakes).read(&mut bytes), Ok(n) if n == bytes.len()) {}
                }),
                LISTEN => self.accept(),
                token => {
                    let Some(key) = self.tokens.get(&token).copied() else {
                        continue;
                    };
                    if let (true, Some(reader)) = (event.writable, self.mine.get(&key)) {
                        work.touch(key, &reader.link);
                    }
                    if event.readable {
                        match due.iter_mut().find(|(other, _)| *other == key) {
                            Some(entry) => entry.1 = true,
                            None => due.push((key, true)),
                        }
                    }
                }
            }
        }
        self.ready = ready;
        for (key, readable) in due {
            if let Some(end) = self.read(key, readable, &mut work) {
                work.ended.push((key, end));
            } else if self.mine.get(&key).is_some_and(|reader| reader.backlog) {
                self.backlog.push(key);
            }
        }
        self.settle(work);
        waited
    }

    /// Does what other threads left: connections to read, to let go of, to wait for room on.
    fn take_left(&mut self, work: &mut Work) {
        for left in self.mailbox.post.take() {
            match left {
                Left::Given(key, link) => {
                    self.last_token += 1;
                    let token = self.last_token;
                    // One the system will not wait on is never read: it is closed instead.
                    if let Err(error) = self.waiter.add(link.stream.as_fd(), token) {
                        log::warn!("broker: closing {key:?}: cannot wait on it: {error}");
                        work.ended.push((key, Ending::Close));
                        continue;
                    }
                    self.tokens.insert(token, key);
                    let (inbox, backlog, wants_room) = (Inbox::new(), false, false);
                    self.mine.insert(
                        key,
                        Reader {
                            link,
                            inbox,
                            backlog,
                            token,
                            wants_room,
                        },
                    );
                }
                Left::Closed(key) => self.let_go(key),
                Left::Drain(key) => {
                    // What was read of it before is handed on in the next turn, as its process's.
                    if self.mine.contains_key(&key) && !self.backlog.contains(&key) {
                        self.backlog.push(key);
                    }
                    self.mind_room(key);
                }
                Left::Stalled(key) => self.mind_room(key),
            }
        }
    }

    /// Stops reading `key` and closes its socket; the descriptor goes with the last hold on it.
    fn let_go(&mut self, key: Key) {
        if let Some(reader) = self.mine.remove(&key) {
            self.tokens.remove(&reader.token);
            self.backlog.retain(|other| *other != key);
            let fd = reader.link.stream.as_fd();
            // Its descriptor may outlive this: another thread may still hold the link.
            let _ = self.waiter.remove(fd, reader.token, reader.wants_room);
            let _ = reader.link.stream.shutdown(Shutdown::Both);
        }
        // A connection that goes may give its descriptor back: the listener tries now.
        if let Some(until) = &mut self.resting {
            *until = Instant::now();
        }
    }

    /// Waits for room on `key`'s socket if its queue is blocked, and no longer if it is not.
    fn mind_room(&mut self, key: Key) {
        let Some(reader) = self.mine.get_mut(&key) else {
            return;
        };
        let wants = !reader.link.closed.get() && reader.link.out.is_blocked();
        if wants != reader.wants_room {
            let fd = reader.link.stream.as_fd();
            if self.waiter.writable(fd, reader.token, wants).is_ok() {
                reader.wants_room = wants;
            }
        }
    }

    fn accept(&mut self) {
        let Some(listener) = &self.listener else {
            return;
        };
        // An error is nothing to accept now, or one the next turn tries again.
        let short = loop {
            #[cfg(test)]
            let tried = {
                self.accept_tries += 1;
                if self.accept_short {
                    Err(Errno::MFILE.into())
                } else {
                    listener.accept()
                }
            };
            #[cfg(not(test))]
            let tried = listener.accept();
            let stream = match tried {
                Ok((stream, _)) => stream,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break None,
                Err(error) if short_of_descriptors(&error) => break Some(error),
                Err(error) => {
                    log::warn!("broker: cannot accept a connection: {error}");
                    break None;
                }
            };
            self.short_logged = false;
            match (self.shared.credentials)(&stream) {
                Ok(peer) => {
                    let mut state = self.shared.state();
                    let process = state.broker.connect(peer, false);
                    self.shared
                        .attach(&mut state, Key::Process(process), stream);
                }
                Err(error) => log::warn!("broker: refusing a connection: no credentials: {error}"),
            }
        };
        if let Some(error) = short {
            self.rest_listener(&error);
        }
    }

    /// Takes the listener out of the wait: by level, its waiting connection ends every wait.
    fn rest_listener(&mut self, error: &io::Error) {
        let Some(listener) = &self.listener else {
            return;
        };
        if !self.short_logged {
            log::warn!("broker: cannot accept a connection, trying again later: {error}");
            self.short_logged = true;
        }
        match self.waiter.remove(listener.as_fd(), LISTEN, false) {
            Ok(()) => self.resting = Some(Instant::now() + LISTEN_REST),
            Err(error) => log::warn!("broker: cannot stop waiting on the listener: {error}"),
        }
    }

    /// Puts a resting listener back in the wait once its rest is over.
    fn wake_listener(&mut self) {
        let (Some(until), Some(listener)) = (self.resting, &self.listener) else {
            return;
        };
        if Instant::now() < until {
            return;
        }
        match self.waiter.add(listener.as_fd(), LISTEN) {
            Ok(()) => self.resting = None,
            Err(error) => {
                // `Polled::add` takes a descriptor: short of one is the rest already logged.
                if !(short_of_descriptors(&error) && self.short_logged) {
                    log::warn!("broker: cannot wait on the listener again: {error}");
                }
                self.resting = Some(Instant::now() + LISTEN_REST);
            }
        }
    }

    /// Reads `key` once if `readable` and hands on a turn's worth of frames; `Some` if it ends.
    fn read(&mut self, key: Key, readable: bool, work: &mut Work) -> Option<Ending> {
        let Some(reader) = self.mine.get_mut(&key) else {
            return Some(Ending::Close);
        };
        let read = readable && !reader.backlog;
        #[cfg(test)]
        if read {
            let mut starved = self.shared.starved.lock().expect("test lock poisoned");
            if let Some(at) = starved.iter().position(|other| *other == key) {
                starved.remove(at);
                reader.inbox.__lose_descriptors(Vec::new(), true);
            }
        }
        if read {
            match reader.inbox.fill(&reader.link.stream, false) {
                Ok(_) => {}
                // A process or thread that ended: the ordinary way a connection goes.
                Err(StreamError::Closed) => {
                    log::debug!("broker: {key:?} closed its connection");
                    return Some(Ending::Close);
                }
                Err(StreamError::Io(error)) if peer_gone(&error) => {
                    log::debug!("broker: {key:?} is gone: {error}");
                    return Some(Ending::Close);
                }
                Err(error) => {
                    log::warn!("broker: closing {key:?}: read failed: {error}");
                    return Some(Ending::Close);
                }
            }
        }
        let mut out = Vec::new();
        let mut end = None;
        let mut state = self.shared.state();
        let drains = reader.link.drains.get().copied();
        // Closed by another thread since the wait: the broker has been told.
        if reader.link.closed.get() && drains.is_none() {
            return None;
        }
        reader.backlog = true;
        for _ in 0..FRAMES_A_TURN {
            let (header, body, descriptors, marked) = match reader.inbox.frame() {
                Ok(Some(Frame::Whole(header, body, descriptors))) => {
                    (header, body, Some(descriptors), false)
                }
                Ok(Some(Frame::Lost(header, body, marked))) => (header, body, None, marked),
                Ok(None) => {
                    reader.backlog = false;
                    break;
                }
                Err(error) => {
                    log::warn!("broker: closing {key:?}: {error}");
                    end = Some(Ending::Close);
                    break;
                }
            };
            let frame = match ToBroker::decode(header, body) {
                Ok(frame) => frame,
                Err(error) => {
                    log::warn!("broker: closing {key:?}: a frame it cannot decode: {error}");
                    end = Some(Ending::Close);
                    break;
                }
            };
            if let Some(process) = drains {
                if !state.broker.orphan_frame(process, frame, &mut out) {
                    log::debug!("broker: closing {key:?}: its process is gone");
                    end = Some(Ending::Close);
                    break;
                }
                continue;
            }
            let Some(mut descriptors) = descriptors else {
                // No numbers here for its descriptors, or its sender left them out: it fails alone.
                let level = match marked {
                    // Its sender's failure, which its sender logs; a peer may mark any frame.
                    true => log::Level::Debug,
                    false => log::Level::Warn,
                };
                let done = match (key, frame) {
                    (Key::Thread(thread), frame) => {
                        log::log!(
                            level,
                            "broker: {key:?} sent a frame that came without its descriptors"
                        );
                        state.broker.thread_frame_lost(thread, frame, &mut out)
                    }
                    // The thread's end went with them: the thread's wait for `ThreadOk` ends.
                    (Key::Process(process), ToBroker::AddThread) => {
                        log::log!(
                            level,
                            "broker: {key:?} lost a thread's connection with its descriptor"
                        );
                        state.broker.thread_lost(process);
                        Ok(())
                    }
                    (Key::Process(_), _) => Err(Violation::WrongConnection),
                };
                if let Err(violation) = done {
                    log::warn!("broker: closing {key:?}: {violation}");
                    end = Some(Ending::Drain);
                    break;
                }
                continue;
            };
            let done = match key {
                Key::Process(process) => match state.broker.process_frame(process, frame, &mut out)
                {
                    // A thread is its connection: one that came with no descriptor is none.
                    Ok(Some(thread)) => match descriptors.pop() {
                        Some(descriptor) => {
                            // On the table before its `ThreadOk` is queued below.
                            let stream = UnixStream::from(descriptor);
                            self.shared.attach(&mut state, Key::Thread(thread), stream);
                            Ok(())
                        }
                        None => Err("a thread's connection with no socket".to_owned()),
                    },
                    Ok(None) => Ok(()),
                    Err(violation) => Err(violation.to_string()),
                },
                Key::Thread(thread) => state
                    .broker
                    .thread_frame(thread, frame, descriptors, &mut out)
                    .map_err(|violation| violation.to_string()),
            };
            if let Err(why) = done {
                log::warn!("broker: closing {key:?}: {why}");
                end = Some(Ending::Drain);
                break;
            }
        }
        // Under the lock the frames were taken under: the queues get the broker's order.
        self.shared.queue(&mut state, out, work);
        end
    }

    /// Writes what was queued and closes what ended, until neither leaves anything.
    fn settle(&mut self, mut work: Work) {
        loop {
            for (key, link) in std::mem::take(&mut work.touched) {
                if !link.closed.get() && !link.flush(key, &self.mailbox) {
                    work.ended.push((key, Ending::Drain));
                }
                // For one this thread reads: room is waited for while its queue is blocked.
                self.mind_room(key);
            }
            let Some((key, end)) = work.ended.pop() else {
                return;
            };
            let mut state = self.shared.state();
            let link = match end {
                Ending::Close => state.drop_link(key),
                Ending::Drain => state.drain_link(key),
            };
            if link.is_none() {
                // Off the table already. One this thread drained has ended: nobody else lets go.
                let drained = self
                    .mine
                    .get(&key)
                    .and_then(|reader| reader.link.drains.get());
                if end == Ending::Close && drained.is_some() {
                    drop(state);
                    self.let_go(key);
                }
                continue;
            }
            let mut out = Vec::new();
            match key {
                Key::Process(process) => {
                    state.end_drains(process);
                    state.broker.process_closed(process, &mut out);
                }
                Key::Thread(thread) => state.broker.thread_closed(thread, &mut out),
            }
            self.shared.queue(&mut state, out, &mut work);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::socket::StreamError;
    use crate::wire::{FromBroker, Offsets, Outgoing, VERSION};
    use std::os::fd::AsFd;
    use std::sync::atomic::AtomicBool;
    use std::thread::JoinHandle;

    const TF_ACCEPT_FDS: u32 = 0x10;
    const ACCEPTS_FDS: u32 = 0x100;

    /// One end of a connection, as a process holds it: frames out, frames in.
    struct End {
        stream: UnixStream,
        inbox: Inbox,
    }

    impl End {
        fn new(stream: UnixStream) -> Self {
            let inbox = Inbox::new();
            End { stream, inbox }
        }

        fn send(&self, frame: ToBroker<'_>, descriptors: &[BorrowedFd<'_>]) -> io::Result<()> {
            let mut bytes = Vec::new();
            frame.encode(&mut bytes).expect("a frame");
            let mut sent = send(&self.stream, &bytes, descriptors, true)?;
            while sent < bytes.len() {
                sent += send(&self.stream, &bytes[sent..], &[], true)?;
            }
            Ok(())
        }

        /// Waits for the next frame and gives it, with its descriptors, to `take`.
        fn next<T>(&mut self, take: impl FnOnce(FromBroker<'_>, Vec<OwnedFd>) -> T) -> T {
            loop {
                match self.inbox.frame().expect("frames") {
                    Some(Frame::Whole(header, body, descriptors)) => {
                        let frame = FromBroker::decode(header, body).expect("a frame");
                        return take(frame, descriptors);
                    }
                    Some(lost @ Frame::Lost(..)) => panic!("{lost:?}"),
                    None => {}
                }
                self.inbox.fill(&self.stream, true).expect("more to read");
            }
        }

        /// A process's first frames; `true` if it is to be the context manager.
        fn hello(&mut self, manager: bool) {
            let hello = ToBroker::Hello {
                version: VERSION,
                receive_limit: 1 << 20,
            };
            self.send(hello, &[]).expect("sent");
            self.next(|frame, _| assert!(matches!(frame, FromBroker::HelloOk { .. })));
            if manager {
                let register = ToBroker::SetContextManager { flags: ACCEPTS_FDS };
                self.send(register, &[]).expect("sent");
                self.next(|frame, _| assert_eq!(frame, FromBroker::Status(0)));
            }
        }

        /// A thread's connection, made as the library makes it.
        fn thread(&self) -> End {
            let (mine, theirs) = UnixStream::pair().expect("a pair");
            self.send(ToBroker::AddThread, &[theirs.as_fd()])
                .expect("sent");
            let mut thread = End::new(mine);
            thread.next(|frame, _| assert_eq!(frame, FromBroker::ThreadOk));
            thread
        }
    }

    struct Running {
        stop: Arc<AtomicBool>,
        shared: Arc<Shared>,
        turns: Option<JoinHandle<Server>>,
    }

    impl Running {
        fn start(mut server: Server) -> Self {
            let stop = Arc::new(AtomicBool::new(false));
            let stopped = Arc::clone(&stop);
            let shared = Arc::clone(&server.shared);
            let turns = std::thread::spawn(move || {
                while !stopped.load(Ordering::Relaxed) {
                    server.turn(Some(Duration::from_millis(5))).expect("a turn");
                }
                server
            });
            let turns = Some(turns);
            Running {
                stop,
                shared,
                turns,
            }
        }

        fn connections(&self) -> usize {
            self.shared.state().links.len()
        }

        /// The thread connection made last.
        #[cfg(not(target_vendor = "apple"))]
        fn newest_thread(&self) -> Key {
            let state = self.shared.state();
            let threads = state.links.keys().filter_map(|key| match key {
                Key::Thread(thread) => Some(*thread),
                Key::Process(_) => None,
            });
            Key::Thread(threads.max().expect("a thread"))
        }

        /// The next read of `key` finds the system out of descriptor numbers.
        #[cfg(not(target_vendor = "apple"))]
        fn starve(&self, key: Key) {
            self.shared.starved.lock().expect("test lock").push(key);
        }

        fn stop(mut self) -> Server {
            self.stop.store(true, Ordering::Relaxed);
            self.turns
                .take()
                .expect("running")
                .join()
                .expect("no panic")
        }
    }

    fn nobody(_: &UnixStream) -> io::Result<Peer> {
        Err(io::ErrorKind::Unsupported.into())
    }

    /// A server with a context manager adopted, and the manager's ends.
    fn with_manager(credentials: Credentials) -> (Server, End, End) {
        let mut server = Server::new(credentials).expect("a server");
        let (mine, theirs) = UnixStream::pair().expect("a pair");
        server.adopt(theirs, Peer { pid: 1, euid: 0 }, true);
        (
            server,
            End::new(mine),
            End::new(UnixStream::pair().expect("a pair").0),
        )
    }

    /// A parcel of one `BINDER_TYPE_FD` object and `text`.
    fn with_descriptor(text: &[u8]) -> (Vec<u8>, [u8; 8]) {
        let mut data = vec![0u8; 24];
        data[..4].copy_from_slice(&0x6664_2a85u32.to_le_bytes());
        data.extend_from_slice(text);
        (data, 0u64.to_le_bytes())
    }

    /// A call and its reply across real sockets, a descriptor each way, and the end of a process.
    #[test]
    fn a_call_and_its_reply_cross_the_sockets_with_their_descriptors() {
        let (mut server, mut manager, _) = with_manager(nobody);
        let (mine, theirs) = UnixStream::pair().expect("a pair");
        server.adopt(
            theirs,
            Peer {
                pid: 42,
                euid: 1000,
            },
            false,
        );
        let mut client = End::new(mine);
        let running = Running::start(server);

        manager.hello(true);
        let mut serving = manager.thread();
        serving
            .send(ToBroker::Wait { consumed: 1 }, &[])
            .expect("sent");
        client.hello(false);
        let mut caller = client.thread();

        // The call carries one end of a pair; the manager writes into it.
        let (mut kept, given) = UnixStream::pair().expect("a pair");
        let (data, offsets) = with_descriptor(b"ping");
        let call = Outgoing {
            handle: 0,
            code: 5,
            flags: TF_ACCEPT_FDS,
            data: &data,
            offsets: Offsets::from_le_bytes(&offsets).expect("one offset"),
            fd_count: 1,
        };
        caller
            .send(ToBroker::Transaction(call), &[given.as_fd()])
            .expect("sent");
        drop(given);
        let buffer = serving.next(|frame, mut descriptors| {
            let FromBroker::Transaction(call) = frame else {
                panic!("{frame:?}");
            };
            assert_eq!(
                (call.code, call.sender_pid, call.sender_euid),
                (5, 42, 1000)
            );
            assert_eq!((&call.data[24..], call.fd_count), (&b"ping"[..], 1));
            let mut received = UnixStream::from(descriptors.pop().expect("the descriptor"));
            received.write_all(b"through").expect("written");
            call.buffer
        });
        let mut through = [0u8; 7];
        kept.read_exact(&mut through).expect("read");
        assert_eq!(&through, b"through");

        // The reply carries one back, behind the completion that is written with it.
        let (mut kept, given) = UnixStream::pair().expect("a pair");
        let (data, offsets) = with_descriptor(b"pong");
        let reply = Outgoing {
            handle: 0,
            code: 0,
            flags: 0,
            data: &data,
            offsets: Offsets::from_le_bytes(&offsets).expect("one offset"),
            fd_count: 1,
        };
        serving
            .send(ToBroker::FreeBuffer(buffer), &[])
            .expect("sent");
        serving
            .send(ToBroker::Reply(reply), &[given.as_fd()])
            .expect("sent");
        drop(given);
        // Read alone, the completion brings no descriptor: they go with the reply's first byte.
        let mut complete = [0u8; crate::wire::HEADER_LEN];
        let mut space = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(4))];
        let mut control = rustix::net::RecvAncillaryBuffer::new(&mut space);
        let mut into = [io::IoSliceMut::new(&mut complete)];
        let flags = rustix::net::RecvFlags::WAITALL;
        let read = rustix::net::recvmsg(&caller.stream, &mut into, &mut control, flags);
        assert_eq!(read.expect("read").bytes, complete.len());
        assert_eq!(
            control.drain().count(),
            0,
            "a descriptor ahead of its frame"
        );
        let header = crate::wire::Header::decode(complete).expect("a header");
        let frame = FromBroker::decode(header, &[]).expect("a frame");
        assert_eq!(frame, FromBroker::TransactionComplete);
        caller.next(|frame, mut descriptors| {
            let FromBroker::Reply(reply) = frame else {
                panic!("{frame:?}");
            };
            assert_eq!(&reply.data[24..], b"pong");
            let mut received = UnixStream::from(descriptors.pop().expect("the descriptor"));
            received.write_all(b"back").expect("written");
        });
        let mut back = [0u8; 4];
        kept.read_exact(&mut back).expect("read");
        assert_eq!(&back, b"back");

        // The client ends: its process and its thread go, the manager's two stay.
        drop(client);
        let mut end = [0u8; 1];
        assert_eq!(
            caller.stream.read(&mut end).expect("closed by the server"),
            0
        );
        let server = running.stop();
        assert_eq!(server.connections(), 2);
    }

    /// Frames whose descriptors the broker's process lost fail alone; their connections stay.
    #[test]
    #[cfg(not(target_vendor = "apple"))]
    fn frames_whose_descriptors_the_broker_lost_fail_alone() {
        const TF_ONE_WAY: u32 = 0x01;
        let (mut server, mut manager, _) = with_manager(nobody);
        let (mine, theirs) = UnixStream::pair().expect("a pair");
        let peer = Peer { pid: 42, euid: 0 };
        let client_process = server.adopt(theirs, peer, false);
        let mut client = End::new(mine);
        let running = Running::start(server);
        manager.hello(true);
        let mut serving = manager.thread();
        let serving_key = running.newest_thread();
        serving
            .send(ToBroker::Wait { consumed: 1 }, &[])
            .expect("sent");
        client.hello(false);
        let mut caller = client.thread();
        let caller_key = running.newest_thread();
        let (data, offsets) = with_descriptor(b"ping");
        let offsets = Offsets::from_le_bytes(&offsets).expect("one offset");
        let parcel = |code, flags| Outgoing {
            handle: 0,
            code,
            flags: TF_ACCEPT_FDS | flags,
            data: &data,
            offsets,
            fd_count: 1,
        };
        let plain = |code| Outgoing {
            handle: 0,
            code,
            flags: 0,
            data: b"",
            offsets: Offsets::EMPTY,
            fd_count: 0,
        };
        let served = |serving: &mut End| {
            serving.next(|frame, _| match frame {
                FromBroker::Transaction(call) => (call.code, call.buffer),
                other => panic!("{other:?}"),
            })
        };

        // A call and a oneway call: the caller is failed; the manager is given neither.
        for flags in [0, TF_ONE_WAY] {
            running.starve(caller_key);
            let call = ToBroker::Transaction(parcel(5, flags));
            caller.send(call, &[]).expect("sent");
            caller.next(|frame, _| assert_eq!(frame, FromBroker::FailedReply));
        }
        caller
            .send(ToBroker::Transaction(plain(6)), &[])
            .expect("sent");
        let (code, buffer) = served(&mut serving);
        assert_eq!(code, 6, "the caller's connection stays");

        // A reply: its caller is failed, and the replier takes the next call.
        running.starve(serving_key);
        let reply = ToBroker::Reply(parcel(0, 0));
        serving.send(reply, &[]).expect("sent");
        caller.next(|frame, _| assert_eq!(frame, FromBroker::TransactionComplete));
        caller.next(|frame, _| assert_eq!(frame, FromBroker::FailedReply));
        serving
            .send(ToBroker::FreeBuffer(buffer), &[])
            .expect("sent");
        serving
            .send(ToBroker::Wait { consumed: 2 }, &[])
            .expect("sent");
        caller
            .send(ToBroker::Transaction(plain(7)), &[])
            .expect("sent");
        assert_eq!(served(&mut serving).0, 7, "the replier's connection stays");

        // A thread's connection whose descriptor was lost: no thread, and the process stays.
        running.starve(Key::Process(client_process));
        client.send(ToBroker::AddThread, &[]).expect("sent");
        let _again = client.thread();
        // The manager's process and thread, the client's and its two threads.
        assert_eq!(running.stop().connections(), 5);
    }

    /// How many parcels the broker holds for the context manager's process.
    fn parcels_held(manager: &mut End) -> usize {
        manager.send(ToBroker::State, &[]).expect("sent");
        manager.next(|frame, _| {
            let FromBroker::State { text, .. } = frame else {
                panic!("{frame:?}");
            };
            let text = std::str::from_utf8(text).expect("text");
            let line = text.lines().find(|line| line.contains(" manager:"));
            let held = line.and_then(|line| line.split("parcels held ").nth(1));
            let held = held.and_then(|held| held.split(',').next());
            held.expect("parcels held").parse().expect("a count")
        })
    }

    /// Waits up to five seconds for `done`.
    fn eventually(what: &str, mut done: impl FnMut() -> bool) {
        let started = Instant::now();
        while !done() {
            assert!(started.elapsed() < Duration::from_secs(5), "{what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// A manager with a client, and what makes the manager's threads take the client's calls.
    struct Served {
        manager: End,
        caller: End,
        /// The client's process: its connection closing would close the caller's.
        _client: End,
    }

    impl Served {
        fn start() -> (Running, Self) {
            let (mut server, mut manager, _) = with_manager(nobody);
            let (mine, theirs) = UnixStream::pair().expect("a pair");
            server.adopt(theirs, Peer { pid: 42, euid: 0 }, false);
            let mut client = End::new(mine);
            let running = Running::start(server);
            manager.hello(true);
            client.hello(false);
            let caller = client.thread();
            let _client = client;
            let served = Served {
                manager,
                caller,
                _client,
            };
            (running, served)
        }

        /// A new thread of the manager's, given a call from the client: its parcel's number.
        fn take(&mut self, code: u32) -> (End, u64) {
            let mut serving = self.manager.thread();
            serving
                .send(ToBroker::Wait { consumed: 1 }, &[])
                .expect("sent");
            let call = Outgoing {
                handle: 0,
                code,
                flags: 0,
                data: b"",
                offsets: Offsets::EMPTY,
                fd_count: 0,
            };
            self.caller
                .send(ToBroker::Transaction(call), &[])
                .expect("sent");
            let buffer = serving.next(|frame, _| match frame {
                FromBroker::Transaction(call) if call.code == code => call.buffer,
                other => panic!("{other:?}"),
            });
            (serving, buffer)
        }

        /// The caller's call went with the thread that had it.
        fn ended(&mut self) {
            let caller = &mut self.caller;
            caller.next(|frame, _| assert_eq!(frame, FromBroker::TransactionComplete));
            caller.next(|frame, _| assert_eq!(frame, FromBroker::DeadReply));
        }
    }

    /// A thread that breaks the protocol is drained: its process's frames, behind it or after.
    #[test]
    fn a_thread_that_breaks_the_protocol_has_its_process_frames_taken_to_the_end() {
        let (running, mut served) = Served::start();
        let ahead = ToBroker::Wait { consumed: u64::MAX };

        // Behind the violation, in the same write.
        let (mut first, buffer) = served.take(5);
        let mut frames = Vec::new();
        ahead.encode(&mut frames).expect("a frame");
        ToBroker::FreeBuffer(buffer)
            .encode(&mut frames)
            .expect("a frame");
        first.stream.write_all(&frames).expect("written");
        assert!(matches!(
            first.inbox.fill(&first.stream, true),
            Err(StreamError::Closed)
        ));
        served.ended();
        eventually("the parcel went back", || {
            parcels_held(&mut served.manager) == 0
        });

        // After the close, as a thread that has not read since writes.
        let (mut second, buffer) = served.take(6);
        second.send(ahead, &[]).expect("sent");
        assert!(matches!(
            second.inbox.fill(&second.stream, true),
            Err(StreamError::Closed)
        ));
        served.ended();
        let mut frames = Vec::new();
        ToBroker::FreeBuffer(buffer)
            .encode(&mut frames)
            .expect("a frame");
        let call = Outgoing {
            handle: 0,
            code: 7,
            flags: 0,
            data: b"",
            offsets: Offsets::EMPTY,
            fd_count: 0,
        };
        ToBroker::Transaction(call)
            .encode(&mut frames)
            .expect("a frame");
        second.stream.write_all(&frames).expect("taken");
        eventually("the parcel went back", || {
            parcels_held(&mut served.manager) == 0
        });
        // The call needed the thread: the next thread is given the caller's, not it.
        let (_third, _) = served.take(8);

        // Each drained connection is let go of once its thread closes it.
        drop((first, second));
        let mut server = running.stop();
        let started = Instant::now();
        while server.mine.len() != server.connections() {
            assert!(started.elapsed() < Duration::from_secs(5), "still read");
            server.turn(Some(Duration::from_millis(5))).expect("a turn");
        }
    }

    /// A thread the broker cannot write to is drained too: what it writes after is its process's.
    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn a_thread_whose_write_fails_has_its_process_frames_taken_after() {
        let (running, mut served) = Served::start();
        let (serving, buffer) = served.take(5);
        let before = running.connections();
        // Linux fails a write to a socket whose peer reads no more (`EPIPE`).
        serving.stream.shutdown(Shutdown::Read).expect("shut down");
        let nobody = Outgoing {
            handle: 99,
            code: 1,
            flags: 0,
            data: b"",
            offsets: Offsets::EMPTY,
            fd_count: 0,
        };
        // Refused at once, to the thread.
        serving
            .send(ToBroker::Transaction(nobody), &[])
            .expect("sent");
        eventually("the thread was let go of", || {
            running.connections() == before - 1
        });
        served.ended();
        serving
            .send(ToBroker::FreeBuffer(buffer), &[])
            .expect("taken");
        eventually("the parcel went back", || {
            parcels_held(&mut served.manager) == 0
        });
        running.stop();
    }

    /// A drained thread's reader stops waiting for room its queue, discarded, no longer wants.
    #[test]
    fn a_drained_thread_waits_for_no_room() {
        let (running, served) = Served::start();
        let serving = served.manager.thread();
        serving
            .send(ToBroker::Wait { consumed: 1 }, &[])
            .expect("sent");
        // More than any socket takes: the thread reads none of it.
        let data = vec![0; 768 * 1024];
        let call = Outgoing {
            handle: 0,
            code: 5,
            flags: 0,
            data: &data,
            offsets: Offsets::EMPTY,
            fd_count: 0,
        };
        served
            .caller
            .send(ToBroker::Transaction(call), &[])
            .expect("sent");
        let mut server = running.stop();
        let wants_room = |server: &Server| server.mine.values().any(|reader| reader.wants_room);
        let started = Instant::now();
        while !wants_room(&server) {
            assert!(started.elapsed() < Duration::from_secs(5), "no stall");
            server.turn(Some(Duration::from_millis(5))).expect("a turn");
        }
        let before = server.connections();
        serving
            .send(ToBroker::Wait { consumed: u64::MAX }, &[])
            .expect("sent");
        while server.connections() == before {
            assert!(started.elapsed() < Duration::from_secs(5), "not drained");
            server.turn(Some(Duration::from_millis(5))).expect("a turn");
        }
        server.turn(Some(Duration::from_millis(5))).expect("a turn");
        assert!(!wants_room(&server));
    }

    /// A thread's connection still read to its end is closed whole when its process's ends.
    #[test]
    fn a_drained_thread_is_let_go_of_with_its_process() {
        let (running, served) = Served::start();
        let Served {
            manager: _manager,
            caller,
            _client: client,
        } = served;
        let ahead = ToBroker::Wait { consumed: u64::MAX };
        let draining = |server: &Server| -> usize {
            let state = server.shared.state();
            state.draining.values().map(Vec::len).sum()
        };
        let read_out = |server: &mut Server, more: usize| {
            let started = Instant::now();
            while server.mine.len() != server.connections() + more {
                assert!(started.elapsed() < Duration::from_secs(5), "still read");
                server.turn(Some(Duration::from_millis(5))).expect("a turn");
            }
        };

        // One drained to its end before the next is drained: the list keeps only the next.
        let other = client.thread();
        let before = running.connections();
        other.send(ahead, &[]).expect("sent");
        eventually("the thread was let go of", || {
            running.connections() == before - 1
        });
        drop(other);
        let mut server = running.stop();
        read_out(&mut server, 0);
        let running = Running::start(server);

        // The caller breaks the protocol, then neither writes nor closes: it is read to no end.
        caller.send(ahead, &[]).expect("sent");
        eventually("the thread was let go of", || {
            running.connections() == before - 2
        });
        let server = running.stop();
        assert_eq!(draining(&server), 1);
        let running = Running::start(server);

        drop(client);
        eventually("the process was let go of", || {
            running.connections() == before - 3
        });
        let mut server = running.stop();
        read_out(&mut server, 0);
        assert_eq!(draining(&server), 0);
        drop(caller);
    }

    /// A process that connects to the listening socket is who the system says it is.
    #[test]
    fn a_listening_socket_takes_processes_with_their_credentials() {
        let path = std::env::temp_dir().join(format!("rsbinder-broker-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let (mut server, mut manager, _) = with_manager(peer_credentials);
        server
            .listen(UnixListener::bind(&path).expect("bound"))
            .expect("listening");
        let running = Running::start(server);
        manager.hello(true);
        let mut serving = manager.thread();
        serving
            .send(ToBroker::Wait { consumed: 1 }, &[])
            .expect("sent");

        let mut client = End::new(UnixStream::connect(&path).expect("connected"));
        client.hello(false);
        // Not the context manager, wherever it connected from.
        let register = ToBroker::SetContextManager { flags: 0 };
        client.send(register, &[]).expect("sent");
        client.next(|frame, _| assert_eq!(frame, FromBroker::Status(-1)));
        let caller = client.thread();
        let call = Outgoing {
            handle: 0,
            code: 9,
            flags: 0,
            data: b"",
            offsets: Offsets::EMPTY,
            fd_count: 0,
        };
        caller.send(ToBroker::Transaction(call), &[]).expect("sent");
        let me = peer_credentials(&caller.stream).expect("this process");
        serving.next(|frame, _| {
            let FromBroker::Transaction(call) = frame else {
                panic!("{frame:?}");
            };
            assert_eq!((call.sender_pid, call.sender_euid), (me.pid, me.euid));
        });
        running.stop();
        std::fs::remove_file(&path).expect("removed");
    }

    #[test]
    fn bytes_that_are_no_frame_and_frames_out_of_place_close_the_connection() {
        let (mut server, mut manager, _) = with_manager(nobody);
        let (garbage, theirs) = UnixStream::pair().expect("a pair");
        server.adopt(theirs, Peer { pid: 7, euid: 7 }, false);
        let (early, theirs) = UnixStream::pair().expect("a pair");
        server.adopt(theirs, Peer { pid: 8, euid: 8 }, false);
        let running = Running::start(server);
        manager.hello(true);

        let mut garbage = End::new(garbage);
        send(&garbage.stream, &[0xff; 64], &[], true).expect("sent");
        assert!(matches!(
            garbage.inbox.fill(&garbage.stream, true),
            Err(StreamError::Closed)
        ));
        // A frame before the hello.
        let mut early = End::new(early);
        early.send(ToBroker::SetMaxThreads(1), &[]).expect("sent");
        assert!(matches!(
            early.inbox.fill(&early.stream, true),
            Err(StreamError::Closed)
        ));
        // A thread that breaks the protocol loses its connection; its process keeps its own.
        let mut wrong = manager.thread();
        wrong
            .send(ToBroker::AddThread, &[wrong.stream.as_fd()])
            .expect("sent");
        assert!(matches!(
            wrong.inbox.fill(&wrong.stream, true),
            Err(StreamError::Closed)
        ));
        let _kept = manager.thread();
        assert_eq!(running.stop().connections(), 2);
    }

    /// A peer that keeps sending and never reads is closed once its queue passes the limit.
    #[test]
    fn a_peer_that_never_reads_is_closed_at_the_limit() {
        let (server, mut manager, _) = with_manager(nobody);
        let running = Running::start(server);
        manager.hello(true);
        // Each of these is answered on the same connection, and the answers are never read.
        let mut frames = Vec::new();
        for _ in 0..1024 {
            ToBroker::NodeInfoForRef { handle: 1 }
                .encode(&mut frames)
                .expect("a frame");
        }
        let mut closed = false;
        for _ in 0..4096 {
            if manager.stream.write_all(&frames).is_err() {
                closed = true;
                break;
            }
        }
        assert!(closed, "the server kept queueing");
        assert_eq!(running.stop().connections(), 0);
    }

    /// A thread that serves calls as the library does, until one with `QUIT` as its code.
    fn serve(mut serving: End) {
        const QUIT: u32 = 99;
        // `ThreadOk` is read; from here each frame read is counted before the next wait.
        let mut taken = 1;
        loop {
            let wait = ToBroker::Wait { consumed: taken };
            serving.send(wait, &[]).expect("sent");
            let (buffer, code, data) = serving.next(|frame, _| match frame {
                FromBroker::Transaction(call) => (call.buffer, call.code, call.data.to_vec()),
                other => panic!("{other:?}"),
            });
            let reply = Outgoing {
                handle: 0,
                code: 0,
                flags: 0,
                data: &data,
                offsets: Offsets::EMPTY,
                fd_count: 0,
            };
            serving
                .send(ToBroker::FreeBuffer(buffer), &[])
                .expect("sent");
            // Nothing comes back for a reply: the call was the one frame read.
            serving.send(ToBroker::Reply(reply), &[]).expect("sent");
            taken += 1;
            if code == QUIT {
                return;
            }
        }
    }

    /// One sync call and its reply's bytes.
    fn call(caller: &mut End, code: u32, data: &[u8]) -> Vec<u8> {
        let call = Outgoing {
            handle: 0,
            code,
            flags: 0,
            data,
            offsets: Offsets::EMPTY,
            fd_count: 0,
        };
        caller.send(ToBroker::Transaction(call), &[]).expect("sent");
        caller.next(|frame, _| assert_eq!(frame, FromBroker::TransactionComplete));
        let (buffer, data) = caller.next(|frame, _| match frame {
            FromBroker::Reply(reply) => (reply.buffer, reply.data.to_vec()),
            other => panic!("{other:?}"),
        });
        caller
            .send(ToBroker::FreeBuffer(buffer), &[])
            .expect("sent");
        data
    }

    /// A system out of descriptors rests the listener, not a try each turn, and takes it after.
    #[test]
    fn a_listener_short_of_descriptors_rests_and_accepts_after() {
        let path = std::env::temp_dir().join(format!("rsbinder-short-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut server = Server::new(peer_credentials).expect("a server");
        server
            .listen(UnixListener::bind(&path).expect("bound"))
            .expect("listening");
        server.accept_short = true;
        let _waiting = UnixStream::connect(&path).expect("connected");
        let started = Instant::now();
        let turn = Some(Duration::from_millis(50));
        while started.elapsed() < Duration::from_millis(300) {
            server.turn(turn).expect("a turn");
        }
        assert!(server.accept_tries <= 10, "{} tries", server.accept_tries);
        server.accept_short = false;
        let started = Instant::now();
        while server.connections() == 0 {
            assert!(started.elapsed() < Duration::from_secs(5), "never accepted");
            server.turn(turn).expect("a turn");
        }
        std::fs::remove_file(&path).expect("removed");
    }

    /// A listener the system will not wait on is refused, and the one before it is waited on again.
    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn a_listener_the_system_will_not_wait_on_leaves_the_one_before_listening() {
        let path = std::env::temp_dir().join(format!("rsbinder-relisten-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut server = Server::new(peer_credentials).expect("a server");
        server
            .listen(UnixListener::bind(&path).expect("bound"))
            .expect("listening");
        // The wait's own set: epoll refuses to wait on itself (`EINVAL`).
        let own = server
            .waiter
            .set()
            .try_clone_to_owned()
            .expect("a duplicate");
        let refused = server
            .listen(UnixListener::from(own))
            .map_err(|e| e.raw_os_error());
        assert_eq!(refused, Err(Some(rustix::io::Errno::INVAL.raw_os_error())));
        let _waiting = UnixStream::connect(&path).expect("connected");
        let started = Instant::now();
        while server.connections() == 0 {
            let waited = started.elapsed() < Duration::from_secs(5);
            assert!(waited, "the listener before was not waited on again");
            server
                .turn(Some(Duration::from_millis(50)))
                .expect("a turn");
        }
        std::fs::remove_file(&path).expect("removed");
    }

    /// Processes come and go on every I/O thread at once, and each is greeted: no wake is lost.
    #[test]
    fn connections_made_and_closed_at_once_are_all_taken() {
        const CLIENTS: usize = 6;
        const ROUNDS: usize = 150;
        let path = std::env::temp_dir().join(format!("rsbinder-churn-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let (mut first, mut manager, _) = with_manager(peer_credentials);
        first
            .listen(UnixListener::bind(&path).expect("bound"))
            .expect("listening");
        let others = [(); 3].map(|()| first.another().expect("one more"));
        let mut running = vec![Running::start(first)];
        running.extend(others.map(Running::start));
        manager.hello(true);

        let clients: Vec<JoinHandle<()>> = (0..CLIENTS)
            .map(|_| {
                let path = path.clone();
                std::thread::spawn(move || {
                    for _ in 0..ROUNDS {
                        let stream = UnixStream::connect(&path).expect("connected");
                        // A connection its I/O thread never takes is never answered.
                        let limit = Some(Duration::from_secs(10));
                        stream.set_read_timeout(limit).expect("a limit");
                        let mut client = End::new(stream);
                        client.hello(false);
                        let (mine, theirs) = UnixStream::pair().expect("a pair");
                        mine.set_read_timeout(limit).expect("a limit");
                        client
                            .send(ToBroker::AddThread, &[theirs.as_fd()])
                            .expect("sent");
                        let mut thread = End::new(mine);
                        thread.next(|frame, _| assert_eq!(frame, FromBroker::ThreadOk));
                    }
                })
            })
            .collect();
        for client in clients {
            client.join().expect("every connection was answered");
        }
        for running in running {
            running.stop();
        }
        std::fs::remove_file(&path).expect("removed");
    }

    /// Across I/O threads, each caller gets its own replies in the order it called.
    #[test]
    fn calls_cross_between_connections_of_different_io_threads() {
        const CALLERS: u8 = 6;
        const CALLS: u32 = 400;
        let (mut first, mut manager, _) = with_manager(nobody);
        let second = first.another().expect("a second");
        let third = first.another().expect("a third");
        let (mine, theirs) = UnixStream::pair().expect("a pair");
        first.adopt(theirs, Peer { pid: 9, euid: 9 }, false);
        let mut client = End::new(mine);
        let running = [first, second, third].map(Running::start);

        manager.hello(true);
        client.hello(false);
        let servers: Vec<JoinHandle<()>> = (0..3)
            .map(|_| {
                let serving = manager.thread();
                std::thread::spawn(move || serve(serving))
            })
            .collect();
        let callers: Vec<JoinHandle<()>> = (0..CALLERS)
            .map(|id| {
                let mut caller = client.thread();
                std::thread::spawn(move || {
                    for number in 0..CALLS {
                        let mut data = vec![id; 1 + usize::from(id) * 300];
                        data.extend_from_slice(&number.to_le_bytes());
                        assert_eq!(call(&mut caller, 1, &data), data, "caller {id} #{number}");
                    }
                })
            })
            .collect();
        for caller in callers {
            caller.join().expect("every reply was the caller's own");
        }
        // One for each server: a thread that answered it serves no more.
        let mut last = client.thread();
        for _ in &servers {
            call(&mut last, 99, b"");
        }
        for server in servers {
            server.join().expect("served to the end");
        }
        drop((manager, client, last));
        let mut left = usize::MAX;
        for _ in 0..200 {
            std::thread::sleep(Duration::from_millis(5));
            left = running[0].connections();
            if left == 0 {
                break;
            }
        }
        assert_eq!(left, 0, "every connection closed with its process");
        for running in running {
            running.stop();
        }
    }
}
