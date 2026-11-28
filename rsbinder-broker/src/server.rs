// Copyright 2026 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The broker on its sockets: [`Server`] reads and writes the frames of its
//! connections and passes what happens to a [`Broker`].
//!
//! A `Server` is one I/O thread's part of it, driven by that thread with one
//! [`turn`](Server::turn) after another. [`Server::new`] makes the first and
//! [`another`](Server::another) one more for another thread; all of them
//! share one broker. A turn waits in `poll` for one of its own connections
//! to become readable or writable, reads what there is, gives the broker
//! each frame, and writes what the broker answers. Nothing in a turn waits
//! for one peer:
//!
//! * Every read and write is without waiting. What a socket has no room
//!   for stays in the connection's queue until `poll` says it has.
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
//!   connection, and never across a system call.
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

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use rustix::event::{poll, PollFd, PollFlags, Timespec};

use crate::broker::ids::IdMap;
use crate::broker::{Action, Broker, Peer, ProcessId, ThreadId};
use crate::socket::{send, Inbox};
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

/// Bytes to write, and the descriptors that go with the first of them.
struct Chunk {
    bytes: Vec<u8>,
    written: usize,
    descriptors: Vec<OwnedFd>,
}

/// What is to be written to a connection, in the order the broker decided it.
#[derive(Default)]
struct Outbox {
    chunks: VecDeque<Chunk>,
    /// The bytes not yet written, those of a chunk a thread has taken out to write among them.
    queued: usize,
    /// A thread is writing: it goes on until `chunks` is empty or the socket has no room.
    writing: bool,
}

impl Outbox {
    fn queue(&mut self, bytes: Vec<u8>, descriptors: Vec<OwnedFd>) {
        if bytes.is_empty() {
            return;
        }
        self.queued += bytes.len();
        // Bytes with no descriptors of their own follow the last chunk's: one `sendmsg` for both.
        if let Some(last) = self.chunks.back_mut().filter(|_| descriptors.is_empty()) {
            last.bytes.extend_from_slice(&bytes);
            return;
        }
        let written = 0;
        self.chunks.push_back(Chunk {
            bytes,
            written,
            descriptors,
        });
    }
}

/// What other threads leave for one I/O thread, and how they wake it.
struct Mailbox {
    /// The end written to; the thread waits on the other.
    wake: UnixStream,
    /// A byte is on its way and not yet read: more need not be written.
    woken: AtomicBool,
    /// Connections given to the thread that it has not taken yet.
    arrived: Mutex<Vec<(Key, Arc<Link>)>>,
}

impl Mailbox {
    /// Ends the thread's wait. What it is woken for is in place before this is called.
    fn wake(&self) {
        if !self.woken.swap(true, Ordering::SeqCst) {
            // No room is bytes unread already: the thread wakes for those.
            let _ = (&self.wake).write(&[0]);
        }
    }
}

/// A connection as every I/O thread sees it: where to write, and who reads.
struct Link {
    stream: UnixStream,
    out: Mutex<Outbox>,
    /// The socket had no room for all of `out`: its reader waits for room.
    blocked: AtomicBool,
    /// Off the table of connections; its reader drops it at its next turn.
    closed: AtomicBool,
    /// The I/O thread that reads it.
    owner: Arc<Mailbox>,
}

impl Link {
    fn out(&self) -> MutexGuard<'_, Outbox> {
        self.out.lock().expect("broker outbox lock poisoned")
    }

    /// Writes what the socket takes, for the thread whose mailbox is `from`; `false` is to close.
    fn flush(&self, from: &Arc<Mailbox>) -> bool {
        let mut out = self.out();
        // The thread that writes takes what was queued since, in order, before it stops.
        if out.writing {
            return true;
        }
        out.writing = true;
        let mut alive = true;
        let blocked = loop {
            let Some(mut chunk) = out.chunks.pop_front() else {
                break false;
            };
            // Not under the lock: queueing, which holds the broker's lock, never waits for a write.
            drop(out);
            let with: Vec<BorrowedFd<'_>> = chunk.descriptors.iter().map(AsFd::as_fd).collect();
            let sent = send(&self.stream, &chunk.bytes[chunk.written..], &with, false);
            drop(with);
            out = self.out();
            let Ok(sent) = sent else {
                alive = false;
                break false;
            };
            if sent > 0 {
                // They went with the first byte, and are the peer's now.
                chunk.descriptors.clear();
                chunk.written += sent;
                out.queued -= sent;
            }
            if chunk.written < chunk.bytes.len() {
                // Back at the front: what was queued meanwhile is behind it.
                out.chunks.push_front(chunk);
                if sent == 0 {
                    break true;
                }
            }
        };
        out.writing = false;
        alive = alive && out.queued <= QUEUE_LIMIT;
        let was = self.blocked.swap(blocked, Ordering::SeqCst);
        drop(out);
        // Its reader is the one that waits for room, and does not know yet that it should.
        if alive && blocked && !was && !Arc::ptr_eq(&self.owner, from) {
            self.owner.wake();
        }
        alive
    }
}

/// What the one lock guards: the broker, and the connections it may write to.
struct State {
    broker: Broker<OwnedFd>,
    links: IdMap<Key, Arc<Link>>,
}

impl State {
    /// Takes `key` off the table and closes its socket; `None` if it was off already.
    fn drop_link(&mut self, key: Key) -> Option<Arc<Link>> {
        let link = self.links.remove(&key)?;
        link.closed.store(true, Ordering::SeqCst);
        // The peer learns now; the descriptor itself goes when its reader lets go of it.
        let _ = link.stream.shutdown(Shutdown::Both);
        link.owner.wake();
        Some(link)
    }
}

struct Shared {
    state: Mutex<State>,
    credentials: Credentials,
    /// One for each I/O thread.
    mailboxes: Mutex<Vec<Arc<Mailbox>>>,
    /// How many connections were given out: the next goes to this many modulo the threads.
    given: AtomicUsize,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("broker state lock poisoned")
    }

    /// Puts `stream` on the table as `key`'s connection and gives it to an I/O thread to read.
    fn attach(&self, state: &mut State, key: Key, stream: UnixStream) {
        let owner = {
            let mailboxes = self.mailboxes.lock().expect("broker threads lock poisoned");
            let at = self.given.fetch_add(1, Ordering::Relaxed) % mailboxes.len().max(1);
            Arc::clone(&mailboxes[at])
        };
        let link = Arc::new(Link {
            stream,
            out: Mutex::new(Outbox::default()),
            blocked: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            owner: Arc::clone(&owner),
        });
        state.links.insert(key, Arc::clone(&link));
        let mut arrived = owner.arrived.lock().expect("broker mailbox lock poisoned");
        arrived.push((key, link));
        drop(arrived);
        owner.wake();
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
            let mut outbox = link.out();
            // Descriptors go with the first byte of their frame: a write that starts there.
            let mut frames = frames;
            if !descriptors.is_empty() {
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
    /// Connections to close and report to the broker.
    ended: Vec<Key>,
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
}

/// One I/O thread's part of a broker on its sockets. See the [module](self).
pub struct Server {
    shared: Arc<Shared>,
    mailbox: Arc<Mailbox>,
    /// The end of the mailbox's socket that is read.
    wakes: UnixStream,
    listener: Option<UnixListener>,
    /// The connections this thread reads.
    mine: IdMap<Key, Reader>,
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
        };
        let shared = Arc::new(Shared {
            state: Mutex::new(state),
            credentials,
            mailboxes: Mutex::new(Vec::new()),
            given: AtomicUsize::new(0),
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
            woken: AtomicBool::new(false),
            arrived: Mutex::new(Vec::new()),
        });
        let mut mailboxes = shared
            .mailboxes
            .lock()
            .expect("broker threads lock poisoned");
        mailboxes.push(Arc::clone(&mailbox));
        drop(mailboxes);
        Ok(Server {
            shared,
            mailbox,
            wakes,
            listener: None,
            mine: IdMap::default(),
        })
    }

    /// Accepts processes on `listener` from the next turn on.
    ///
    /// # Errors
    ///
    /// The socket's, on being made not to wait.
    pub fn listen(&mut self, listener: UnixListener) -> io::Result<()> {
        listener.set_nonblocking(true)?;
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
    /// `poll`'s own failure. A connection's failure closes that connection.
    pub fn turn(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        self.take_arrived();
        let backlog = self.mine.values().any(|reader| reader.backlog);
        let timeout = if backlog {
            Some(Duration::ZERO)
        } else {
            timeout
        };
        let timeout = timeout.map(|limit| Timespec {
            tv_sec: i64::try_from(limit.as_secs()).unwrap_or(i64::MAX),
            tv_nsec: limit.subsec_nanos().into(),
        });
        let keys: Vec<Key> = self.mine.keys().copied().collect();
        let mut waits: Vec<PollFd<'_>> = Vec::with_capacity(keys.len() + 2);
        for key in &keys {
            let reader = &self.mine[key];
            // What is read is handled before more is read: the socket holds the rest back.
            let mut events = PollFlags::empty();
            if !reader.backlog {
                events |= PollFlags::IN;
            }
            if reader.link.blocked.load(Ordering::SeqCst) {
                events |= PollFlags::OUT;
            }
            waits.push(PollFd::new(&reader.link.stream, events));
        }
        waits.push(PollFd::new(&self.wakes, PollFlags::IN));
        if let Some(listener) = &self.listener {
            waits.push(PollFd::new(listener, PollFlags::IN));
        }
        loop {
            match poll(&mut waits, timeout.as_ref()) {
                Err(rustix::io::Errno::INTR) => {}
                Err(error) => return Err(error.into()),
                Ok(_) => break,
            }
        }
        let ready: Vec<PollFlags> = waits.iter().map(PollFd::revents).collect();
        drop(waits);

        if !ready[keys.len()].is_empty() {
            // Cleared before the bytes are read: whoever wakes from here on writes one again.
            self.mailbox.woken.store(false, Ordering::SeqCst);
            let mut bytes = [0u8; 64];
            while matches!((&self.wakes).read(&mut bytes), Ok(read) if read == bytes.len()) {}
        }
        if ready.len() > keys.len() + 1 && !ready[keys.len() + 1].is_empty() {
            self.accept();
        }
        let mut work = Work::default();
        for (key, ready) in keys.into_iter().zip(ready) {
            let Some(reader) = self.mine.get(&key) else {
                continue;
            };
            if ready.contains(PollFlags::OUT) {
                work.touch(key, &reader.link);
            }
            let readable = ready.intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR);
            if (readable || reader.backlog) && !self.read(key, readable, &mut work) {
                work.ended.push(key);
            }
        }
        self.settle(work);
        Ok(())
    }

    /// Takes the connections given to this thread and lets go of those that were closed.
    fn take_arrived(&mut self) {
        let arrived = {
            let arrived = self.mailbox.arrived.lock();
            std::mem::take(&mut *arrived.expect("broker mailbox lock poisoned"))
        };
        for (key, link) in arrived {
            let (inbox, backlog) = (Inbox::new(), false);
            self.mine.insert(
                key,
                Reader {
                    link,
                    inbox,
                    backlog,
                },
            );
        }
        self.mine
            .retain(|_, reader| !reader.link.closed.load(Ordering::SeqCst));
    }

    fn accept(&mut self) {
        let Some(listener) = &self.listener else {
            return;
        };
        // An error is nothing to accept now, or a system short of descriptors: the next turn tries.
        while let Ok((stream, _)) = listener.accept() {
            if let Ok(peer) = (self.shared.credentials)(&stream) {
                let mut state = self.shared.state();
                let process = state.broker.connect(peer, false);
                self.shared
                    .attach(&mut state, Key::Process(process), stream);
            }
        }
    }

    /// Reads `key` once if `readable` and hands on a turn's worth of frames; `false` is to close.
    fn read(&mut self, key: Key, readable: bool, work: &mut Work) -> bool {
        let Some(reader) = self.mine.get_mut(&key) else {
            return false;
        };
        let read = readable && !reader.backlog;
        if read && reader.inbox.fill(&reader.link.stream, false).is_err() {
            return false;
        }
        let mut out = Vec::new();
        let mut alive = true;
        let mut state = self.shared.state();
        // Closed by another thread since the wait: the broker has been told.
        if reader.link.closed.load(Ordering::SeqCst) {
            return true;
        }
        reader.backlog = true;
        for _ in 0..FRAMES_A_TURN {
            let (header, body, mut descriptors) = match reader.inbox.frame() {
                Ok(Some(frame)) => frame,
                Ok(None) => {
                    reader.backlog = false;
                    break;
                }
                Err(_) => {
                    alive = false;
                    break;
                }
            };
            let Ok(frame) = ToBroker::decode(header, body) else {
                alive = false;
                break;
            };
            alive = match key {
                Key::Process(process) => match state.broker.process_frame(process, frame, &mut out)
                {
                    // A thread is its connection: one that came with no descriptor is none.
                    Ok(Some(thread)) => match descriptors.pop() {
                        Some(descriptor) => {
                            // On the table before its `ThreadOk` is queued below.
                            let stream = UnixStream::from(descriptor);
                            self.shared.attach(&mut state, Key::Thread(thread), stream);
                            true
                        }
                        None => false,
                    },
                    Ok(None) => true,
                    Err(_) => false,
                },
                Key::Thread(thread) => state
                    .broker
                    .thread_frame(thread, frame, descriptors, &mut out)
                    .is_ok(),
            };
            if !alive {
                break;
            }
        }
        // Under the lock the frames were taken under: the queues get the broker's order.
        self.shared.queue(&mut state, out, work);
        alive
    }

    /// Writes what was queued and closes what ended, until neither leaves anything.
    fn settle(&mut self, mut work: Work) {
        loop {
            for (key, link) in std::mem::take(&mut work.touched) {
                if !link.closed.load(Ordering::SeqCst) && !link.flush(&self.mailbox) {
                    work.ended.push(key);
                }
            }
            let Some(key) = work.ended.pop() else {
                return;
            };
            let mut state = self.shared.state();
            if state.drop_link(key).is_none() {
                continue;
            }
            let mut out = Vec::new();
            match key {
                Key::Process(process) => state.broker.process_closed(process, &mut out),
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
                if let Some((header, body, descriptors)) = self.inbox.frame().expect("frames") {
                    let frame = FromBroker::decode(header, body).expect("a frame");
                    return take(frame, descriptors);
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
        serving.next(|frame, _| assert_eq!(frame, FromBroker::TransactionComplete));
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

    #[test]
    fn queued_bytes_share_a_write_up_to_a_frame_with_descriptors() {
        let (_, theirs) = UnixStream::pair().expect("a pair");
        let mut outbox = Outbox::default();
        outbox.queue(vec![1, 2], Vec::new());
        outbox.queue(vec![3], Vec::new());
        assert_eq!(outbox.chunks.len(), 1);
        outbox.queue(vec![4, 5], vec![OwnedFd::from(theirs)]);
        outbox.queue(vec![6], Vec::new());
        let chunks: Vec<(&[u8], usize)> = outbox
            .chunks
            .iter()
            .map(|chunk| (&chunk.bytes[..], chunk.descriptors.len()))
            .collect();
        assert_eq!(chunks, [(&[1, 2, 3][..], 0), (&[4, 5, 6][..], 1)]);
        assert_eq!(outbox.queued, 6);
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
            serving.send(ToBroker::Reply(reply), &[]).expect("sent");
            serving.next(|frame, _| assert_eq!(frame, FromBroker::TransactionComplete));
            taken += 2;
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
