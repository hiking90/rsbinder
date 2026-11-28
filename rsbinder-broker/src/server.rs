// Copyright 2026 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The broker on its sockets: [`Server`] owns the connections, reads and
//! writes their frames, and passes what happens to a [`Broker`].
//!
//! One thread drives it, with one [`turn`](Server::turn) after another. A
//! turn waits in `poll` for a connection to become readable or writable,
//! reads what there is, gives the broker each frame, and writes what the
//! broker answers. Nothing in a turn waits for one peer:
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

use std::collections::VecDeque;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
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

struct Connection {
    stream: UnixStream,
    inbox: Inbox,
    outbox: VecDeque<Chunk>,
    /// The bytes of `outbox` not yet written.
    queued: usize,
    /// Frames were left in `inbox` by the turn's limit.
    backlog: bool,
}

impl Connection {
    fn new(stream: UnixStream) -> Self {
        Connection {
            stream,
            inbox: Inbox::new(),
            outbox: VecDeque::new(),
            queued: 0,
            backlog: false,
        }
    }

    fn queue(&mut self, bytes: Vec<u8>, descriptors: Vec<OwnedFd>) {
        if bytes.is_empty() {
            return;
        }
        self.queued += bytes.len();
        // Bytes with no descriptors of their own follow the last chunk's: one `sendmsg` for both.
        if let Some(last) = self.outbox.back_mut().filter(|_| descriptors.is_empty()) {
            last.bytes.extend_from_slice(&bytes);
            return;
        }
        let written = 0;
        self.outbox.push_back(Chunk {
            bytes,
            written,
            descriptors,
        });
    }

    /// Writes what the socket takes. `false` is a connection to close.
    fn flush(&mut self) -> bool {
        while let Some(chunk) = self.outbox.front_mut() {
            let with: Vec<BorrowedFd<'_>> = chunk.descriptors.iter().map(AsFd::as_fd).collect();
            match send(&self.stream, &chunk.bytes[chunk.written..], &with, false) {
                Ok(0) => break,
                Ok(sent) => {
                    // They went with the first byte, and are the peer's now.
                    chunk.descriptors.clear();
                    chunk.written += sent;
                    self.queued -= sent;
                    if chunk.written == chunk.bytes.len() {
                        self.outbox.pop_front();
                    }
                }
                Err(_) => return false,
            }
        }
        self.queued <= QUEUE_LIMIT
    }
}

/// A broker and its connections. See the [module](self).
pub struct Server {
    broker: Broker<OwnedFd>,
    listener: Option<UnixListener>,
    credentials: Credentials,
    connections: IdMap<Key, Connection>,
}

impl Server {
    /// A server nobody is connected to. `credentials` is asked about each
    /// connection a listening socket accepts.
    pub fn new(credentials: Credentials) -> Self {
        Server {
            broker: Broker::new(),
            listener: None,
            credentials,
            connections: IdMap::default(),
        }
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
        let process = self.broker.connect(peer, local);
        let connection = Connection::new(stream);
        self.connections.insert(Key::Process(process), connection);
        process
    }

    /// How many connections there are, of processes and of threads.
    pub fn connections(&self) -> usize {
        self.connections.len()
    }

    /// Waits up to `timeout`, or without limit, for something to do, and does it.
    ///
    /// # Errors
    ///
    /// `poll`'s own failure. A connection's failure closes that connection.
    pub fn turn(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        let backlog = self
            .connections
            .values()
            .any(|connection| connection.backlog);
        let timeout = if backlog {
            Some(Duration::ZERO)
        } else {
            timeout
        };
        let timeout = timeout.map(|limit| Timespec {
            tv_sec: i64::try_from(limit.as_secs()).unwrap_or(i64::MAX),
            tv_nsec: limit.subsec_nanos().into(),
        });
        let keys: Vec<Key> = self.connections.keys().copied().collect();
        let mut waits: Vec<PollFd<'_>> = Vec::with_capacity(keys.len() + 1);
        for key in &keys {
            let connection = &self.connections[key];
            // What is read is handled before more is read: the socket holds the rest back.
            let mut events = PollFlags::empty();
            if !connection.backlog {
                events |= PollFlags::IN;
            }
            if !connection.outbox.is_empty() {
                events |= PollFlags::OUT;
            }
            waits.push(PollFd::new(&connection.stream, events));
        }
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

        if ready.len() > keys.len() && !ready[keys.len()].is_empty() {
            self.accept();
        }
        let mut out = Vec::new();
        let mut ended = Vec::new();
        for (key, ready) in keys.into_iter().zip(ready) {
            let Some(connection) = self.connections.get_mut(&key) else {
                continue;
            };
            let mut alive = true;
            if ready.contains(PollFlags::OUT) {
                alive = connection.flush();
            }
            let readable = ready.intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR);
            if alive && (readable || connection.backlog) {
                alive = self.read(key, readable, &mut out);
            }
            if !alive {
                ended.push(key);
            }
        }
        self.settle(out, ended);
        Ok(())
    }

    fn accept(&mut self) {
        let Some(listener) = &self.listener else {
            return;
        };
        // An error is nothing to accept now, or a system short of descriptors: the next turn tries.
        while let Ok((stream, _)) = listener.accept() {
            if let Ok(peer) = (self.credentials)(&stream) {
                let process = self.broker.connect(peer, false);
                let connection = Connection::new(stream);
                self.connections.insert(Key::Process(process), connection);
            }
        }
    }

    /// Reads `key` once if `readable` and hands on a turn's worth of frames; `false` is to close.
    fn read(&mut self, key: Key, readable: bool, out: &mut Vec<Action<OwnedFd>>) -> bool {
        let Some(connection) = self.connections.get_mut(&key) else {
            return false;
        };
        let read = readable && !connection.backlog;
        if read && connection.inbox.fill(&connection.stream, false).is_err() {
            return false;
        }
        let mut threads = Vec::new();
        let mut alive = true;
        connection.backlog = true;
        for _ in 0..FRAMES_A_TURN {
            let (header, body, mut descriptors) = match connection.inbox.frame() {
                Ok(Some(frame)) => frame,
                Ok(None) => {
                    connection.backlog = false;
                    break;
                }
                Err(_) => return false,
            };
            let Ok(frame) = ToBroker::decode(header, body) else {
                return false;
            };
            alive = match key {
                Key::Process(process) => match self.broker.process_frame(process, frame, out) {
                    // A thread is its connection: one that came with no descriptor is none.
                    Ok(Some(thread)) => match descriptors.pop() {
                        Some(descriptor) => {
                            threads.push((thread, descriptor));
                            true
                        }
                        None => false,
                    },
                    Ok(None) => true,
                    Err(_) => false,
                },
                Key::Thread(thread) => self
                    .broker
                    .thread_frame(thread, frame, descriptors, out)
                    .is_ok(),
            };
            if !alive {
                break;
            }
        }
        for (thread, descriptor) in threads {
            let connection = Connection::new(UnixStream::from(descriptor));
            self.connections.insert(Key::Thread(thread), connection);
        }
        alive
    }

    /// Writes what the broker answered and closes what ended, until neither leaves anything.
    fn settle(&mut self, mut out: Vec<Action<OwnedFd>>, mut ended: Vec<Key>) {
        loop {
            // Written once each, after every answer is queued: a turn's frames in one `sendmsg`.
            let mut written: Vec<Key> = Vec::new();
            for action in out.drain(..) {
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
                        self.connections.remove(&Key::Thread(thread));
                        continue;
                    }
                };
                let Some(connection) = self.connections.get_mut(&key) else {
                    continue;
                };
                // Descriptors go with the first byte of their frame: a write that starts there.
                let mut frames = frames;
                if !descriptors.is_empty() {
                    let with = frames.split_off(at.min(frames.len()));
                    connection.queue(frames, Vec::new());
                    frames = with;
                }
                connection.queue(frames, descriptors);
                if !written.contains(&key) {
                    written.push(key);
                }
            }
            for key in written {
                let flushed = self.connections.get_mut(&key).map(Connection::flush);
                if flushed == Some(false) {
                    ended.push(key);
                }
            }
            let Some(key) = ended.pop() else {
                return;
            };
            if self.connections.remove(&key).is_none() {
                continue;
            }
            match key {
                Key::Process(process) => self.broker.process_closed(process, &mut out),
                Key::Thread(thread) => self.broker.thread_closed(thread, &mut out),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::socket::StreamError;
    use crate::wire::{FromBroker, Offsets, Outgoing, VERSION};
    use std::io::{Read, Write};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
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
        turns: Option<JoinHandle<Server>>,
    }

    impl Running {
        fn start(mut server: Server) -> Self {
            let stop = Arc::new(AtomicBool::new(false));
            let stopped = Arc::clone(&stop);
            let turns = std::thread::spawn(move || {
                while !stopped.load(Ordering::Relaxed) {
                    server.turn(Some(Duration::from_millis(5))).expect("a turn");
                }
                server
            });
            let turns = Some(turns);
            Running { stop, turns }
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
        let mut server = Server::new(credentials);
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
        let (mine, theirs) = UnixStream::pair().expect("a pair");
        let mut connection = Connection::new(mine);
        connection.queue(vec![1, 2], Vec::new());
        connection.queue(vec![3], Vec::new());
        assert_eq!(connection.outbox.len(), 1);
        connection.queue(vec![4, 5], vec![OwnedFd::from(theirs)]);
        connection.queue(vec![6], Vec::new());
        let chunks: Vec<(&[u8], usize)> = connection
            .outbox
            .iter()
            .map(|chunk| (&chunk.bytes[..], chunk.descriptors.len()))
            .collect();
        assert_eq!(chunks, [(&[1, 2, 3][..], 0), (&[4, 5, 6][..], 1)]);
        assert_eq!(connection.queued, 6);
    }
}
