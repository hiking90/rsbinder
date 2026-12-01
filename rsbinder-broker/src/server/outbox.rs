// Copyright 2026 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! What threads of the server share without the broker's lock: a
//! connection's queue of frames to write ([`SendQueue`]) and the flag that
//! makes one byte wake an I/O thread ([`Waker`]).
//!
//! The rules both keep are checked with loom (`loom_tests`, built with
//! `--cfg loom`): frames reach the socket in the order they were queued,
//! none stays behind when the socket has room, the thread that waits for
//! room is told when there is none, and no wake is lost.
//!
//! * One thread writes a queue at a time, and its write runs outside the
//!   queue's lock: adding to a queue, which is done under the broker's lock,
//!   never waits for a write.
//! * The woken thread reads the bytes that woke it and only then lets wakes
//!   ring again ([`Post::hear`]), and looks at what was left for it after
//!   both. While the flag is set a byte is unread or about to be written, or
//!   the thread is between its read and the look that follows. The other
//!   order loses a wake: one that rings between the two has its byte read
//!   with the rest, the flag stays set with no byte behind it, and every
//!   wake after that is taken for one already under way.
//! * [`Waker::heard`] is a swap, as [`Waker::wake`] is, so the two are in
//!   one order on the flag. A wake before a `heard` left what it is for in
//!   place before its swap, which the `heard` has then read past; a wake
//!   after it finds `false` and rings. A store in `heard` would rest the
//!   same on the total order of `SeqCst` stores and loads of two variables,
//!   which loom does not model.
//! * In the models, `turn` is `Server::read` and `settle` of a thread that
//!   does not read the connection, and `reader` is `Server::turn` around
//!   its wait: `Server` does what they do in the same order.

use std::collections::VecDeque;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use crate::socket::{peer_gone, strip};

#[cfg(all(loom, test))]
use loom::sync::{
    atomic::{AtomicBool, Ordering},
    Mutex, MutexGuard,
};
#[cfg(not(all(loom, test)))]
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Mutex, MutexGuard,
};

/// Bytes to write, and the descriptors that go with the first of them.
struct Chunk {
    bytes: Vec<u8>,
    written: usize,
    descriptors: Vec<OwnedFd>,
}

/// What is to be written to a connection, in the order it was queued.
#[derive(Default)]
pub(super) struct Outbox {
    chunks: VecDeque<Chunk>,
    /// The bytes not yet written, those of a chunk a thread has taken out to write among them.
    queued: usize,
    /// A thread is writing: it goes on until `chunks` is empty or the socket has no room.
    writing: bool,
}

impl Outbox {
    pub(super) fn queue(&mut self, bytes: Vec<u8>, descriptors: Vec<OwnedFd>) {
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

    /// Drops what waits in the queue, descriptors and all; a chunk a thread has out stays its own.
    pub(super) fn discard(&mut self) {
        for chunk in self.chunks.drain(..) {
            self.queued -= chunk.bytes.len() - chunk.written;
        }
    }
}

/// What a [`SendQueue::flush`] came to.
pub(super) struct Flushed {
    /// `false` is a connection to close: a write failed, or too much is queued.
    pub(super) alive: bool,
    /// This flush found no room where the one before had: the queue's reader is to be told.
    pub(super) stalled: bool,
    /// The write that failed, when one did; with `alive` false and none, too much is queued.
    pub(super) failed: Option<io::Error>,
}

/// A connection's frames to write. Queued under the broker's lock, written by any thread.
pub(super) struct SendQueue {
    out: Mutex<Outbox>,
    /// The socket had no room for all that was queued: the connection's reader waits for room.
    blocked: AtomicBool,
}

impl SendQueue {
    pub(super) fn new() -> Self {
        SendQueue {
            out: Mutex::new(Outbox::default()),
            blocked: AtomicBool::new(false),
        }
    }

    /// The queue, to add to. Whoever holds the broker's lock while adding adds in its order.
    pub(super) fn lock(&self) -> MutexGuard<'_, Outbox> {
        self.out.lock().expect("broker outbox lock poisoned")
    }

    /// Whether the last flush left something for want of room.
    pub(super) fn is_blocked(&self) -> bool {
        self.blocked.load(Ordering::SeqCst)
    }

    /// Writes with `write`, front first, until none is left or it takes none; alive up to `limit`.
    pub(super) fn flush(
        &self,
        limit: usize,
        mut write: impl FnMut(&[u8], &[BorrowedFd<'_>]) -> io::Result<usize>,
    ) -> Flushed {
        let mut out = self.lock();
        // The thread that writes takes what was queued since, in order, before it stops.
        if out.writing {
            let (alive, stalled, failed) = (true, false, None);
            return Flushed {
                alive,
                stalled,
                failed,
            };
        }
        out.writing = true;
        let mut alive = true;
        let mut failed = None;
        let blocked = loop {
            let Some(mut chunk) = out.chunks.pop_front() else {
                break false;
            };
            drop(out);
            let with: Vec<BorrowedFd<'_>> = chunk.descriptors.iter().map(AsFd::as_fd).collect();
            let sent = write(&chunk.bytes[chunk.written..], &with);
            drop(with);
            // Refused with nothing sent. Logged outside the lock: queuing never waits for a log.
            let carried = !chunk.descriptors.is_empty();
            let refused = matches!(&sent, Err(error) if carried && !peer_gone(error));
            if let (true, Err(error)) = (refused, &sent) {
                log::warn!("broker: a frame goes without its descriptors: {error}");
            }
            out = self.lock();
            let sent = match sent {
                Ok(sent) => sent,
                // The frame goes without them and fails alone.
                Err(_) if refused => {
                    strip(&mut chunk.bytes);
                    chunk.descriptors.clear();
                    out.chunks.push_front(chunk);
                    continue;
                }
                Err(error) => {
                    failed = Some(error);
                    alive = false;
                    break false;
                }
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
        alive = alive && out.queued <= limit;
        // Under the lock: `blocked` is what the flush that ended last found.
        let was = self.blocked.swap(blocked, Ordering::SeqCst);
        drop(out);
        let stalled = alive && blocked && !was;
        Flushed {
            alive,
            stalled,
            failed,
        }
    }
}

/// Makes one byte do for every wake until the thread has read it.
struct Waker {
    /// A byte is on its way and not yet read: more need not be written.
    woken: AtomicBool,
}

impl Waker {
    pub(super) fn new() -> Self {
        Waker {
            woken: AtomicBool::new(false),
        }
    }

    /// Calls `ring` unless a wake not yet heard is under way. What it is for is in place before.
    pub(super) fn wake(&self, ring: impl FnOnce()) {
        if !self.woken.swap(true, Ordering::SeqCst) {
            ring();
        }
    }

    /// The woken thread's step once it has read the bytes: a wake from here on rings again.
    pub(super) fn heard(&self) {
        self.woken.swap(false, Ordering::SeqCst);
    }
}

/// What other threads leave for one I/O thread: items, and the wake that says to look.
pub(super) struct Post<T> {
    waker: Waker,
    left: Mutex<Vec<T>>,
}

impl<T> Post<T> {
    pub(super) fn new() -> Self {
        Post {
            waker: Waker::new(),
            left: Mutex::new(Vec::new()),
        }
    }

    /// Leaves `item` and wakes the thread with `ring`.
    pub(super) fn leave(&self, item: T, ring: impl FnOnce()) {
        let mut left = self.left.lock().expect("broker mailbox lock poisoned");
        left.push(item);
        drop(left);
        self.waker.wake(ring);
    }

    /// The woken thread's first steps: `drain` reads the bytes that woke it, then wakes ring again.
    pub(super) fn hear(&self, drain: impl FnOnce()) {
        drain();
        self.waker.heard();
    }

    /// What was left since the last time, at the start of the thread's turn.
    pub(super) fn take(&self) -> Vec<T> {
        std::mem::take(&mut *self.left.lock().expect("broker mailbox lock poisoned"))
    }
}

/// A connection is closed: set by whoever closes it, before its reader is woken.
pub(super) struct Closed(AtomicBool);

impl Closed {
    pub(super) fn new() -> Self {
        Closed(AtomicBool::new(false))
    }

    pub(super) fn set(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub(super) fn get(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::io::Read;
    use std::os::unix::net::UnixStream;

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

    #[test]
    fn a_flush_stops_at_no_room_and_at_a_failed_write() {
        let queue = SendQueue::new();
        queue.lock().queue(vec![1, 2, 3], Vec::new());
        let (written, room) = (RefCell::new(Vec::new()), Cell::new(2));
        // One byte a write, while there is room.
        let write = |bytes: &[u8], _: &[BorrowedFd<'_>]| {
            let taken = room.get().min(1);
            room.set(room.get() - taken);
            written.borrow_mut().extend_from_slice(&bytes[..taken]);
            Ok(taken)
        };
        let flushed = queue.flush(usize::MAX, write);
        assert!(flushed.alive && flushed.stalled && queue.is_blocked());
        // Still without room: the reader has been told once.
        let flushed = queue.flush(usize::MAX, write);
        assert!(flushed.alive && !flushed.stalled && queue.is_blocked());
        let past = queue.flush(0, write);
        assert!(!past.alive, "one byte is past a limit of none");
        room.set(1);
        let flushed = queue.flush(usize::MAX, write);
        assert!(flushed.alive && !flushed.stalled && !queue.is_blocked());
        assert_eq!(*written.borrow(), [1, 2, 3]);

        queue.lock().queue(vec![4], Vec::new());
        let failed = |_: &[u8], _: &[BorrowedFd<'_>]| Err(io::ErrorKind::BrokenPipe.into());
        assert!(!queue.flush(usize::MAX, failed).alive);
    }

    /// A discard drops what waits, part-written or with descriptors, not a chunk out for writing.
    #[test]
    fn a_discard_drops_what_waits_and_not_what_is_being_written() {
        let (mut ours, theirs) = UnixStream::pair().expect("a pair");
        let queue = SendQueue::new();
        queue.lock().queue(vec![1, 2, 3], Vec::new());
        queue.lock().queue(vec![4], vec![OwnedFd::from(theirs)]);
        let room = Cell::new(1);
        let write = |_: &[u8], _: &[BorrowedFd<'_>]| {
            let taken = room.get();
            room.set(0);
            Ok(taken)
        };
        assert!(queue.flush(usize::MAX, write).alive);
        assert_eq!(queue.lock().queued, 3, "one byte of the first chunk went");
        queue.lock().discard();
        assert_eq!(queue.lock().queued, 0);
        assert!(queue.lock().chunks.is_empty());
        let mut byte = [0];
        assert_eq!(
            ours.read(&mut byte).expect("a read"),
            0,
            "the descriptor went too"
        );

        queue.lock().queue(vec![5, 6], Vec::new());
        queue.lock().queue(vec![7], vec![OwnedFd::from(ours)]);
        let written = RefCell::new(Vec::new());
        let write = |bytes: &[u8], _: &[BorrowedFd<'_>]| {
            queue.lock().discard();
            written.borrow_mut().extend_from_slice(bytes);
            Ok(bytes.len())
        };
        let flushed = queue.flush(usize::MAX, write);
        assert!(flushed.alive && !queue.is_blocked());
        assert_eq!(*written.borrow(), [5, 6]);
        assert_eq!(queue.lock().queued, 0);
    }

    /// Descriptors the system refuses are left out and the frame marked; the connection stays.
    #[test]
    fn a_frame_whose_descriptors_are_refused_is_written_marked_without_them() {
        let (_, theirs) = UnixStream::pair().expect("a pair");
        let queue = SendQueue::new();
        queue.lock().queue(vec![0; 9], vec![OwnedFd::from(theirs)]);
        let written = RefCell::new(Vec::new());
        let write = |bytes: &[u8], with: &[BorrowedFd<'_>]| {
            if !with.is_empty() {
                return Err(io::Error::from_raw_os_error(libc::ETOOMANYREFS));
            }
            written.borrow_mut().extend_from_slice(bytes);
            Ok(bytes.len())
        };
        let flushed = queue.flush(usize::MAX, write);
        assert!(flushed.alive && flushed.failed.is_none());
        let mut marked = vec![0; 9];
        strip(&mut marked);
        assert_eq!(*written.borrow(), marked);

        // The peer's end is no refusal: the connection closes.
        let (_, theirs) = UnixStream::pair().expect("a pair");
        queue.lock().queue(vec![0; 9], vec![OwnedFd::from(theirs)]);
        let gone = |_: &[u8], _: &[BorrowedFd<'_>]| Err(io::ErrorKind::BrokenPipe.into());
        assert!(!queue.flush(usize::MAX, gone).alive);
    }
}

#[cfg(all(test, loom))]
mod loom_tests {
    use super::*;
    use loom::sync::{Arc, Condvar};
    use loom::thread;

    /// A socket: what was written to it, and how many more bytes it has room for.
    struct Socket(Mutex<(Vec<u8>, usize)>);

    impl Socket {
        fn with_room(room: usize) -> Arc<Self> {
            Arc::new(Socket(Mutex::new((Vec::new(), room))))
        }

        /// One byte a write at most, so that a frame takes more than one.
        fn write(&self, bytes: &[u8]) -> io::Result<usize> {
            let mut socket = self.0.lock().expect("the socket");
            if socket.1 == 0 {
                return Ok(0);
            }
            socket.1 -= 1;
            socket.0.push(bytes[0]);
            Ok(1)
        }

        /// The peer read: room for whatever comes.
        fn make_room(&self) {
            self.0.lock().expect("the socket").1 = usize::MAX;
        }

        fn written(&self) -> Vec<u8> {
            self.0.lock().expect("the socket").0.clone()
        }
    }

    /// The socket pair an I/O thread is woken through: the bytes in it.
    #[derive(Default)]
    struct Bell {
        bytes: Mutex<usize>,
        rung: Condvar,
    }

    impl Bell {
        fn ring(&self) {
            *self.bytes.lock().expect("the bell") += 1;
            self.rung.notify_one();
        }

        /// `poll`, until there is a byte.
        fn wait(&self) {
            let mut bytes = self.bytes.lock().expect("the bell");
            while *bytes == 0 {
                bytes = self.rung.wait(bytes).expect("the bell");
            }
        }

        /// The read of all the bytes there are.
        fn drain(&self) {
            *self.bytes.lock().expect("the bell") = 0;
        }
    }

    struct Wire {
        /// The broker: the number of the next frame it decides.
        broker: Mutex<u8>,
        queue: SendQueue,
        socket: Arc<Socket>,
        /// The mailbox of the thread that reads the connection.
        post: Post<u8>,
        bell: Bell,
    }

    impl Wire {
        fn with_room(room: usize) -> Arc<Self> {
            Arc::new(Wire {
                broker: Mutex::new(0),
                queue: SendQueue::new(),
                socket: Socket::with_room(room),
                post: Post::new(),
                bell: Bell::default(),
            })
        }

        fn flush(&self) -> Flushed {
            self.queue
                .flush(usize::MAX, |bytes, _| self.socket.write(bytes))
        }

        /// What was written is every frame decided, each of two bytes, in the broker's order.
        fn assert_all_written_in_order(&self) {
            let decided = *self.broker.lock().expect("the broker");
            let expected: Vec<u8> = (0..decided).flat_map(|frame| [frame, frame]).collect();
            assert_eq!(self.socket.written(), expected);
            assert!(!self.queue.is_blocked());
        }
    }

    /// A frame decided and queued under the broker's lock, written after; no room wakes the reader.
    fn turn(wire: &Wire) {
        let mut broker = wire.broker.lock().expect("the broker");
        let frame = *broker;
        *broker += 1;
        wire.queue.lock().queue(vec![frame, frame], Vec::new());
        drop(broker);
        if wire.flush().stalled {
            // As `Link::flush` leaves `Left::Stalled`.
            wire.post.leave(0, || wire.bell.ring());
        }
    }

    /// The reading thread: woken unless it saw the queue blocked, then a write while it is blocked.
    fn reader(wire: &Wire) {
        if !wire.queue.is_blocked() {
            wire.bell.wait();
            wire.post.hear(|| wire.bell.drain());
        }
        wire.socket.make_room();
        while wire.queue.is_blocked() {
            assert!(wire.flush().alive);
            // Another thread may be the one writing: this one comes back when it has moved.
            thread::yield_now();
        }
    }

    #[test]
    fn loom_frames_are_written_in_the_order_they_were_decided() {
        loom::model(|| {
            let wire = Wire::with_room(usize::MAX);
            let others: Vec<_> = (0..2)
                .map(|_| {
                    let wire = Arc::clone(&wire);
                    thread::spawn(move || turn(&wire))
                })
                .collect();
            turn(&wire);
            for other in others {
                other.join().expect("no panic");
            }
            wire.assert_all_written_in_order();
        });
    }

    /// The model sees the rule it is there for: queued after the broker's lock, frames cross.
    #[test]
    #[should_panic(expected = "left == right")]
    fn loom_frames_queued_outside_the_brokers_lock_cross() {
        loom::model(|| {
            let wire = Wire::with_room(usize::MAX);
            let unordered = |wire: &Wire| {
                let mut broker = wire.broker.lock().expect("the broker");
                let frame = *broker;
                *broker += 1;
                drop(broker);
                wire.queue.lock().queue(vec![frame, frame], Vec::new());
                wire.flush();
            };
            let other = {
                let wire = Arc::clone(&wire);
                thread::spawn(move || unordered(&wire))
            };
            unordered(&wire);
            other.join().expect("no panic");
            wire.assert_all_written_in_order();
        });
    }

    /// Three threads and a loop that waits for another: bounded, where the others are exhaustive.
    #[test]
    fn loom_a_queue_the_socket_had_no_room_for_is_written_by_its_reader() {
        let mut bounded = loom::model::Builder::new();
        // Three unless `LOOM_MAX_PREEMPTIONS` sets one.
        bounded.preemption_bound.get_or_insert(3);
        bounded.check(|| {
            let wire = Wire::with_room(1);
            let others: Vec<_> = (0..2)
                .map(|_| {
                    let wire = Arc::clone(&wire);
                    thread::spawn(move || turn(&wire))
                })
                .collect();
            reader(&wire);
            for other in others {
                other.join().expect("no panic");
            }
            wire.assert_all_written_in_order();
        });
    }

    /// One thread gives the reader a connection, one closes another: a lost wake waits for ever.
    #[test]
    fn loom_a_connection_given_and_one_closed_both_reach_their_reader() {
        let mut bounded = loom::model::Builder::new();
        // Three unless `LOOM_MAX_PREEMPTIONS` sets one: three wakes and a loop are too many.
        bounded.preemption_bound.get_or_insert(3);
        bounded.check(|| {
            let wire = Wire::with_room(0);
            // As `Shared::attach`, twice: a wake after the reader heard one has to ring again.
            let giver = {
                let wire = Arc::clone(&wire);
                thread::spawn(move || {
                    wire.post.leave(7, || wire.bell.ring());
                    wire.post.leave(8, || wire.bell.ring());
                })
            };
            // As `State::drop_link`, under the broker's lock: here, whether it is on the table.
            let (closed, on_table) = (Arc::new(Closed::new()), Arc::new(Mutex::new(true)));
            let closer = {
                let (wire, closed, on_table) = (
                    Arc::clone(&wire),
                    Arc::clone(&closed),
                    Arc::clone(&on_table),
                );
                thread::spawn(move || {
                    let mut on_table = on_table.lock().expect("the broker");
                    *on_table = false;
                    closed.set();
                    wire.post.leave(9, || wire.bell.ring());
                })
            };
            // As `Server::turn`: what arrived and what closed are looked at before each wait.
            let mut given = Vec::new();
            loop {
                given.extend(wire.post.take());
                // Both connections, in the order they were given, and the one closed.
                let connections: Vec<u8> =
                    given.iter().copied().filter(|left| *left != 9).collect();
                if connections == [7, 8] && given.contains(&9) {
                    assert!(closed.get(), "told of it only once it is so");
                    break;
                }
                // As `Server::read`: frames go to the broker only for a connection on its table.
                let on_table = on_table.lock().expect("the broker");
                assert!(closed.get() || *on_table);
                drop(on_table);
                wire.bell.wait();
                wire.post.hear(|| wire.bell.drain());
            }
            giver.join().expect("no panic");
            closer.join().expect("no panic");
        });
    }
}
