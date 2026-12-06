// Copyright 2022 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The broker in place of the binder driver (**Experimental**, feature
//! `broker`, plan 21).
//!
//! On a system without the driver, [`ProcessState`](crate::ProcessState) is
//! initialised on the path of a broker's Unix socket. What the rest of the
//! crate does to the driver file then comes here and is done to the broker,
//! so that nothing above the driver changes: the same command streams, the
//! same `binder_transaction_data`, the same `Parcel`s.
//!
//! * A `BINDER_WRITE_READ` is [`BrokerProcess::write_read`]. Each command of
//!   the write buffer becomes a frame; a read asks the broker for work
//!   (`Wait`) when none has arrived, waits for a frame, and writes the
//!   `BR_*` commands it stands for into the read buffer, `BR_NOOP` first as
//!   the driver does. A read that takes a transaction, a reply or a death
//!   notification from the socket takes no frame after it, as the driver's
//!   ends with one.
//! * The `BR_TRANSACTION_COMPLETE` of a `BC_REPLY` without objects is made
//!   here when the reply is sent; the broker sends no frame for it. The
//!   driver's says the reply was queued, and what is done with it here is
//!   the same whether it was or not (a reply's failure is logged, not
//!   returned), so the thread does not wait for the broker to say it. A
//!   reply the broker refuses, as it does when the caller waits on something
//!   else, is the one case that differs: its `BR_FAILED_REPLY` comes at a
//!   later read. A reply from a thread whose connection brought no call that
//!   still waits for one is not sent: it is `BR_FAILED_REPLY` here, as the
//!   driver's is to a thread with no call on its stack. That is the reply to
//!   a call that came on a connection the thread has lost since, which the
//!   broker ended with that connection.
//!   What is made here for a command (that `BR_FAILED_REPLY`, a reply's
//!   `BR_TRANSACTION_COMPLETE`) is for the wait that sent the command. A write
//!   that no wait follows, which is `thread_state`'s one more flush of a
//!   reply whose wait failed, has what it made dropped ([`unwaited`]), so
//!   that no later wait takes it for its own.
//!   A reply with objects asks the broker for its completion
//!   (`REPLY_WANTS_COMPLETE`) and waits for it: the `BR_INCREFS` and
//!   `BR_ACQUIRE` for a binder it carries come before, as the driver sends
//!   them, while the reply's parcel still holds that binder.
//! * A `Wait` tells the broker this thread reads with nothing in hand, so that
//!   work for its process may come to it. It goes when the read is about to
//!   wait, and not before: a thread that said so with its reply could be
//!   given a call and then, before it read, make a call of its own (a
//!   `Drop` run between the two may), and the broker would have the two the
//!   wrong way round on its stack. It does not go with a call that waits for
//!   its reply: until the reply the broker gives the thread nothing but what
//!   is that call's.
//! * A transaction's data travels in its frame. Its address in the sender
//!   is read here, as the driver reads it; in the receiver the data is put
//!   in memory of this module's and that address goes into the
//!   `binder_transaction_data`. `BC_FREE_BUFFER` on the address releases the
//!   memory and tells the broker by the number it gave the delivery.
//! * The file descriptors of a transaction's `BINDER_TYPE_FD` objects go as
//!   `SCM_RIGHTS` with its frame, in the order of the objects; received, the
//!   new numbers are written into the objects, which is what the driver
//!   leaves there.
//! * A process has one connection, opened by [`connect`], and each thread
//!   one of its own, made the first time the thread talks to the driver:
//!   one end of a socket pair, the other sent to the broker over the
//!   process's connection. Dropping it is `BINDER_THREAD_EXIT`. A thread
//!   whose thread-locals are gone (it is ending) has none: its reference
//!   counts and returned buffers go on the process's connection, and a call
//!   or a reply from it fails with `EINVAL`, every command of that write
//!   counted as consumed, where the driver still takes a call from a thread
//!   before its `BINDER_THREAD_EXIT`.
//! * The ioctls that have a frame (`BINDER_SET_MAX_THREADS`,
//!   `BINDER_SET_CONTEXT_MGR_EXT`, `BINDER_GET_NODE_INFO_FOR_REF`) are sent
//!   and answered on the process's connection. Those the broker has nothing
//!   for (freezing, extended errors, the oneway spam report) fail with
//!   `ENOTTY`, as on a driver too old to know them.
//!
//! A transaction too large for a frame is refused here with
//! `BR_FAILED_REPLY`, where the driver would refuse it for want of room in
//! its target. A reply too large is `BR_TRANSACTION_COMPLETE` to its thread,
//! as the driver's `in_reply_to` failure path gives the replier, and a
//! `TF_STATUS_CODE` reply of `FAILED_TRANSACTION` goes in its place, which
//! its caller gets as the driver's `BR_FAILED_REPLY` comes to
//! (`FailedTransaction`); the thread keeps its connection and the call it
//! waits on, as it keeps its transaction stack under the driver.
//!
//! What the broker holds for a thread lasts as long as the thread's
//! connection, and no longer: its call stack, what it was sent, whether it
//! reads, whether it is a looper. The broker closes a connection when its
//! thread breaks the protocol, when a write to it fails or when too much
//! waits for it, and has let go of all of that by the time the thread sees
//! the connection closed. So a connection is never replaced in the middle of
//! a call. It closes such a connection to writes only and reads it on to its
//! end: of what the thread writes, before it sees the close and after, the
//! commands that need a thread (a call, a reply, a looper's) were for the
//! thread it has let go of and are dropped, and the rest are the process's,
//! taken as on the process's connection: buffers returned, reference counts,
//! death notifications and their answers. So a write goes through, each
//! command of it taken once, and the thread sees the close at its next read.
//! A read or a write that fails costs the thread its connection, and the
//! `BINDER_WRITE_READ` fails with `EPIPE` (`DeadObject`), every command of
//! it counted as consumed.
//!
//! A write fails where the broker could not read on and closed the
//! connection whole: the bytes were no frame, its read failed, or the
//! process's connection ended. Of the commands it did not read, those that
//! need a thread are dropped, and when the write failed for the close, the
//! process's go on the process's connection, as an ended thread's do; the
//! broker reads no more of the thread's, so none of them overtakes a frame
//! still to be read. A `BC_FREE_BUFFER` goes again whether the socket took
//! it or not, since a buffer's number is never given twice and the broker
//! passes over one it does not hold; any other goes only if the socket took
//! none of it. Those the socket took and the broker had not read when it
//! closed the connection are not applied: only an acknowledgment in the
//! frames could tell which. A write that failed otherwise sends nothing
//! again, as the broker may yet read what the socket took.
//!
//! Either way [`connections_lost`] counts the
//! loss, and a wait for a reply that sees the count change ends with
//! `DeadObject`, since the reply would come to a thread that is no more. The
//! thread's next call makes a new connection, and on it a thread that had
//! entered the pool says again that it is a looper, by the command it said
//! it with: one the broker asked for (`BC_REGISTER_LOOPER`) is counted as
//! started though the broker never read the first.
//!
//! A read that was given commands and then found the stream past reading
//! returns them as a read that succeeded, so that they are acted on like
//! any others. Nothing is started on that connection after: of the next
//! `BINDER_WRITE_READ` that reads or holds a `BC_TRANSACTION`, only the
//! commands that need no thread are written, behind what went before them,
//! and it fails and loses the connection, so that no call is made whose
//! reply could not be read and the broker is not asked for work. One that
//! only answers for what was given (a reply, counts, buffers returned) is
//! written whole.
//!
//! What came on a connection goes with it. The commands the broker had sent
//! on it that the thread had not acted on are dropped, those still in the
//! socket and those read from it alike (`thread_state` empties its read
//! buffer when a `BINDER_WRITE_READ` lost the connection, and returns the
//! buffers of the calls and replies in it): a `BR_RELEASE` or `BR_DECREFS`
//! among them leaves that object's count off, a death notification among
//! them is not delivered, and a call among them is not run. A call the thread
//! was handling gets no reply, as above. A call or reply taken from the
//! socket whose command no read had been given is this module's until one
//! is: dropped with the connection, its descriptors are closed, its memory
//! is freed and its buffer goes back to the broker on the process's
//! connection. What a dropped command would have done to this process's own
//! books is still done: a `BR_CLEAR_DEATH_NOTIFICATION_DONE` taken from the
//! socket is recorded, whether a read had been given it or not, since the
//! broker keeps death notifications by process and has done the clear. It is
//! recorded after the next read of any thread or before the next
//! `link_to_death`, not where the connection was lost
//! (`ProcessState::owe_death_clears`). One still in the socket is not
//! recorded, and a death link made on that handle afterwards is not
//! requested.
//!
//! File descriptors the system will not send (a `BINDER_TYPE_FD` of a number
//! that is not open, the user's limit of descriptors in flight) are left out
//! and the frame marked (`socket::strip`): the broker fails that transaction
//! alone, as the driver fails one whose descriptor it cannot translate
//! (`binder_translate_fd`), and the connection stays.
//!
//! A frame's objects are little-endian (`rsbinder_broker::wire`) and a
//! `Parcel`'s are the host's, and nothing here turns one into the other: on
//! a big-endian host [`connect`] and [`adopt`] fail with `ENOSYS`
//! (`InvalidOperation`).
//!
//! A delivery whose descriptors this process has no numbers for (FreeBSD's
//! `recvmsg` fails with `EMFILE` and drops them; Linux sets `MSG_CTRUNC`)
//! fails alone, as the driver fails one it cannot install
//! (`binder_apply_fd_fixups`), and the thread reads on. Its buffer goes back
//! to the broker at once. A lost reply is `BR_FAILED_REPLY` to the thread
//! that waits for it; a lost call is answered with a `TF_STATUS_CODE` reply
//! of `FAILED_TRANSACTION`, which its caller gets as the driver's
//! `BR_FAILED_REPLY` comes to (`FailedTransaction`), and the read that took
//! it ends with nothing in it; a lost oneway call is dropped. On Apple
//! systems such a frame costs the thread its connection instead, and the
//! read fails with `EMFILE`: the thread's next call makes a new one.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::ops::Range;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, IntoRawFd, OwnedFd};
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use rsbinder_broker::socket::{peer_gone, send, strip, Frame, Inbox, StreamError};
use rsbinder_broker::wire::{FromBroker, Incoming, Node, Offsets, Outgoing, ToBroker};
use rsbinder_broker::wire::{NOTHING_TO_RETURN, REPLY_WANTS_COMPLETE, VERSION};
use rustix::io::Errno;

use crate::binder_object::bytes_at;
use crate::sys::binder;
use crate::transaction_data::TransactionData;
use crate::StatusCode;

/// `sizeof(struct flat_binder_object)`, and of `binder_fd_object`.
const OBJECT_SIZE: usize = 24;

/// A connection: the socket, and what was read from it and not yet taken.
struct Channel {
    stream: UnixStream,
    inbox: Inbox,
}

impl Channel {
    fn new(stream: UnixStream) -> Self {
        let inbox = Inbox::new();
        Channel { stream, inbox }
    }

    /// Writes `bytes`, frames back to back, the descriptors with the first byte.
    fn write(&self, bytes: &[u8], descriptors: &[BorrowedFd<'_>]) -> io::Result<()> {
        self.write_from(bytes, descriptors, &mut 0)
    }

    /// As [`write`](Self::write) from `sent`, which counts the bytes the socket takes.
    fn write_from(
        &self,
        bytes: &[u8],
        descriptors: &[BorrowedFd<'_>],
        sent: &mut usize,
    ) -> io::Result<()> {
        let mut with = descriptors;
        while *sent < bytes.len() {
            *sent += send(&self.stream, &bytes[*sent..], with, true)?;
            with = &[];
        }
        Ok(())
    }

    /// As [`write_from`](Self::write_from) from 0, the descriptors refused left out, frame marked.
    fn write_frames(
        &self,
        frames: &mut [u8],
        descriptors: &[BorrowedFd<'_>],
        sent: &mut usize,
    ) -> io::Result<()> {
        if descriptors.is_empty() {
            return self.write_from(frames, &[], sent);
        }
        match send(&self.stream, frames, descriptors, true) {
            Ok(first) => {
                *sent = first;
                self.write_from(frames, &[], sent)
            }
            // Nothing went with them: `BINDER_TYPE_FD` of a number not open, or none to spare.
            Err(error) if !peer_gone(&error) => {
                log::warn!("a transaction goes without its file descriptors and fails: {error}");
                strip(frames);
                self.write_from(frames, &[], sent)
            }
            Err(error) => Err(error),
        }
    }

    /// Waits for the next frame and gives it to `take`.
    fn next<T>(
        &mut self,
        take: impl FnOnce(FromBroker<'_>, Vec<OwnedFd>) -> T,
    ) -> Result<T, StreamError> {
        loop {
            match self.inbox.frame()? {
                Some(Frame::Whole(header, body, descriptors)) => {
                    let frame = FromBroker::decode(header, body).map_err(StreamError::Wire)?;
                    return Ok(take(frame, descriptors));
                }
                // The answers this waits for carry no descriptors: one that lost some is none.
                Some(Frame::Lost(..)) => return Err(StreamError::Descriptors),
                None => {}
            }
            self.inbox.fill(&self.stream, true)?;
        }
    }
}

/// A frame of a thread's connection as [`Channel::take_if`] gives it.
enum Delivered<'a> {
    /// The frame and its descriptors.
    Whole(FromBroker<'a>, Vec<OwnedFd>),
    /// A frame whose descriptors this process had no numbers for.
    Lost(FromBroker<'a>),
}

/// What became of a frame [`BrokerProcess::receive`] took.
enum Taken {
    /// Its command is in the thread's pending bytes; `Ok(true)` if a read ends with it.
    Command(Result<bool, Errno>),
    /// It was lost: the frames that answer for it, to send before the read ends.
    Lost(Result<Vec<u8>, Errno>),
}

/// The memory a delivered parcel is in, until `BC_FREE_BUFFER` names its address.
struct Lent {
    /// The broker's number for the delivery.
    buffer: u64,
    /// A `Vec`, not a `Box`: a moved box would void the address handed above.
    _words: Vec<u64>,
}

/// A thread's own connection.
struct Link {
    channel: Channel,
    /// The frames taken from it so far: what `Wait` reports.
    taken: u64,
    /// `BR_*` bytes made here and not yet given to a read.
    pending: Vec<u8>,
    /// The delivery whose command is in `pending`: a frame is taken only when that is empty.
    unread: Option<Unread>,
    /// The cookies of the `BR_CLEAR_DEATH_NOTIFICATION_DONE` in `pending`.
    cleared: Vec<u64>,
    /// The calls it brought that wait for a reply and have not had one sent.
    owed: u32,
    /// A write on it failed: the broker's thread behind it is gone or cannot be told from gone.
    broken: bool,
    /// A read failed after it was given commands: the next read or call is what loses it.
    failed: Option<Errno>,
}

/// What of a delivery is still this module's while no read has taken its command.
struct Unread {
    /// The address its `Lent` is under.
    address: usize,
    /// The descriptors whose numbers are in its objects.
    descriptors: Vec<OwnedFd>,
    /// Where its command ends in `pending`.
    bytes: usize,
}

impl Link {
    /// Moves `pending` into `read` at `filled` if it fits: a delivery in it is its reader's then.
    fn give(&mut self, read: &mut [u8], filled: &mut usize) -> bool {
        if self.pending.len() > read.len() - *filled {
            return false;
        }
        read[*filled..*filled + self.pending.len()].copy_from_slice(&self.pending);
        *filled += self.pending.len();
        self.pending.clear();
        self.cleared.clear();
        if let Some(unread) = self.unread.take() {
            for descriptor in unread.descriptors {
                // The parcel made of the command closes it.
                let _ = descriptor.into_raw_fd();
            }
        }
        true
    }
}

impl Drop for Link {
    /// A delivery no read took goes back: its descriptors close, its memory and the broker's room.
    fn drop(&mut self) {
        // A clear the broker has done is done whatever read its command: the process's books.
        crate::ProcessState::owe_death_clears(&self.cleared);
        let (Some(unread), Some(process)) = (self.unread.take(), active()) else {
            return;
        };
        // Each lock is let go before the next is taken; a poisoned one is passed over.
        let lent = process.lent.lock().ok();
        let lent = lent.and_then(|mut lent| lent.remove(&unread.address));
        let buffer = lent.map_or(NOTHING_TO_RETURN, |lent| lent.buffer);
        let Ok(frame) = encoded(ToBroker::FreeBuffer(buffer)) else {
            return;
        };
        // Best effort: a write that fails leaves the broker holding it until the process ends.
        if buffer != NOTHING_TO_RETURN {
            let _ = process
                .control
                .lock()
                .map(|control| control.write(&frame, &[]));
        }
    }
}

/// Whether the read after `batch` sends a `Wait`: the module's rule for it.
fn wait_is_due(link: &Link, batch: &Batch<'_>) -> bool {
    let in_hand = !link.pending.is_empty() || link.channel.inbox.ready();
    !in_hand && !batch.called
}

/// Frames back to back for one `sendmsg`, and the descriptors that go with the first of them.
#[derive(Default)]
struct Batch<'a> {
    frames: Vec<u8>,
    descriptors: Vec<BorrowedFd<'a>>,
    /// A call that waits for its reply is among the frames made.
    called: bool,
    /// Where in `frames` each that needs no thread is, and whether it is a `FreeBuffer`.
    unthreaded: Vec<(Range<usize>, bool)>,
    /// Only the commands that need no thread are made: the connection's read failed.
    threadless: bool,
    /// A write on the thread's connection failed; `true` if the broker had closed it.
    lost: Option<bool>,
}

impl Batch<'_> {
    /// Whether the commands that need a thread are dropped instead of made.
    fn threadless(&self) -> bool {
        self.threadless || self.lost.is_some()
    }
}

/// `Some` for a command that needs no thread; `true` for one the broker takes twice as once.
fn unthreaded(command: u32) -> Option<bool> {
    match command {
        binder::BC_FREE_BUFFER => Some(true),
        binder::BC_INCREFS
        | binder::BC_ACQUIRE
        | binder::BC_RELEASE
        | binder::BC_DECREFS
        | binder::BC_INCREFS_DONE
        | binder::BC_ACQUIRE_DONE
        | binder::BC_REQUEST_DEATH_NOTIFICATION
        | binder::BC_CLEAR_DEATH_NOTIFICATION
        | binder::BC_DEAD_BINDER_DONE => Some(false),
        _ => None,
    }
}

thread_local! {
    static LINK: RefCell<Option<Link>> = const { RefCell::new(None) };
    /// How many connections this thread has lost: [`connections_lost`].
    static LOST: Cell<u64> = const { Cell::new(0) };
    /// The `BC_*` the thread became a looper with, 0 for none: a connection made after says it.
    static LOOPER: Cell<u32> = const { Cell::new(0) };
}

/// How many times this thread's connection ended other than by the thread: each took the
/// broker's thread behind it, with the calls it waited on. A wait that sees the number change
/// has nothing left to wait for.
pub(crate) fn connections_lost() -> u64 {
    LOST.try_with(Cell::get).unwrap_or(0)
}

/// Has the broker close this thread's connection, and returns once it has: a `Wait` ahead of
/// the frames it sent, which it takes for a violation. For tests of what a lost connection does.
///
/// # Errors
///
/// `NotConnected` for a thread with no connection, else the socket's.
#[doc(hidden)]
pub fn __break_this_thread() -> io::Result<()> {
    LINK.with(|slot| {
        let slot = slot.borrow();
        let link = slot.as_ref().ok_or(io::ErrorKind::NotConnected)?;
        let ahead = ToBroker::Wait { consumed: u64::MAX };
        link.channel.write(&encoded(ahead)?, &[])?;
        // A peek that reads nothing is the close; a frame the broker sent before it ends it too.
        let flags = rustix::net::RecvFlags::PEEK;
        loop {
            match rustix::net::recv(&link.channel.stream, &mut [0u8; 1], flags) {
                Err(Errno::INTR) => {}
                peeked => return peeked.map(drop).map_err(io::Error::from),
            }
        }
    })
}

/// Whether a `BC_TRANSACTION` is among the commands of `write`.
fn has_transaction(mut write: &[u8]) -> bool {
    while let Some((command, rest)) = write.split_first_chunk::<4>() {
        let command = u32::from_ne_bytes(*command);
        if command == binder::BC_TRANSACTION {
            return true;
        }
        // `_IOC_SIZE`: the bytes of the command's argument.
        let Some(rest) = rest.get(((command >> 16) & 0x3fff) as usize..) else {
            return false;
        };
        write = rest;
    }
    false
}

/// What a `BINDER_WRITE_READ` fails with for a read that failed with `error`.
fn read_failure(error: Errno) -> Errno {
    // Apple's lost descriptors keep their `EMFILE`; the rest is `EPIPE`.
    let kept = cfg!(target_vendor = "apple") && error == Errno::MFILE;
    if kept || error == Errno::PIPE {
        return error;
    }
    log::warn!("a read from the broker failed, the thread's calls end: {error}");
    Errno::PIPE
}

/// Empties `slot` for a connection that failed: the broker sees the thread end.
fn lose(slot: &mut Option<Link>) {
    *slot = None;
    let _ = LOST.try_with(|lost| lost.set(lost.get() + 1));
}

/// Runs `write`, a `BINDER_WRITE_READ` of this thread that reads nothing and that no wait
/// follows, and drops the `BR_*` made here for its commands (a reply's `BR_FAILED_REPLY` or
/// `BR_TRANSACTION_COMPLETE`): the wait they were for has ended, and the thread's next read
/// would take them for the answer to something else.
pub(crate) fn unwaited<T>(write: impl FnOnce() -> T) -> T {
    let held = || LINK.try_with(|slot| slot.borrow().as_ref().map(|link| link.pending.len()));
    let (before, lost) = (held().ok().flatten().unwrap_or(0), connections_lost());
    let done = write();
    // A connection made or replaced since had nothing to keep.
    let kept = if connections_lost() == lost {
        before
    } else {
        0
    };
    let _ = LINK.try_with(|slot| {
        if let Some(link) = &mut *slot.borrow_mut() {
            // A delivery no read took is the broker's, not this write's: its command stays.
            let delivery = link.unread.as_ref().map_or(0, |unread| unread.bytes);
            link.pending.truncate(kept.max(delivery));
        }
    });
    done
}

/// The process's side of a broker: its connection, and the memory lent to delivered parcels.
pub(crate) struct BrokerProcess {
    control: Mutex<Channel>,
    lent: Mutex<HashMap<usize, Lent>>,
}

static ACTIVE: OnceLock<BrokerProcess> = OnceLock::new();

/// The broker this process is on, if it is on one.
pub(crate) fn active() -> Option<&'static BrokerProcess> {
    #[cfg(test)]
    if let Some(process) = tests::HOME.try_with(Cell::get).ok().flatten() {
        return Some(process);
    }
    ACTIVE.get()
}

/// Whether `path` is a socket: a broker's, where a device node is the driver's.
pub(crate) fn is_socket(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| meta.file_type().is_socket())
}

fn broken(error: StreamError) -> io::Error {
    match error {
        StreamError::Io(error) if !peer_gone(&error) => error,
        // Descriptors the system had no numbers for went with the frame (`EMFILE`, `MSG_CTRUNC`).
        StreamError::Descriptors => io::Error::from_raw_os_error(Errno::MFILE.raw_os_error()),
        // The broker is gone or does not speak the protocol: the driver's `EPIPE`, `DeadObject`.
        _ => io::ErrorKind::BrokenPipe.into(),
    }
}

/// Connects this process to the broker at `path`, to receive `receive_limit` bytes at a time.
///
/// Returns the connection as the file the rest of the crate holds for the driver.
pub(crate) fn connect(path: &Path, max_threads: u32, receive_limit: usize) -> io::Result<File> {
    adopt(UnixStream::connect(path)?, max_threads, receive_limit)
}

/// As [`connect`], on a connection already made: the broker's own process, over a socket pair.
pub(crate) fn adopt(
    stream: UnixStream,
    max_threads: u32,
    receive_limit: usize,
) -> io::Result<File> {
    // A frame's objects are little-endian, a `Parcel`'s the host's: see the module.
    if cfg!(target_endian = "big") {
        log::error!("a broker is not supported on a big-endian host");
        return Err(io::Error::from_raw_os_error(Errno::NOSYS.raw_os_error()));
    }
    // No `MSG_NOSIGNAL` on Apple, and std's `socketpair` sets no `SO_NOSIGPIPE`.
    #[cfg(target_vendor = "apple")]
    rustix::net::sockopt::set_socket_nosigpipe(&stream, true)?;
    let file = File::from(OwnedFd::from(stream.try_clone()?));
    let mut control = Channel::new(stream);
    let hello = ToBroker::Hello {
        version: VERSION,
        receive_limit: u32::try_from(receive_limit).unwrap_or(u32::MAX),
    };
    control.write(&encoded(hello)?, &[])?;
    let greeted = control
        .next(|frame, _| {
            matches!(
                frame,
                FromBroker::HelloOk {
                    version: VERSION,
                    ..
                }
            )
        })
        .map_err(broken)?;
    if !greeted {
        return Err(io::ErrorKind::InvalidData.into());
    }
    control.write(&encoded(ToBroker::SetMaxThreads(max_threads))?, &[])?;
    let process = BrokerProcess {
        control: Mutex::new(control),
        lent: Mutex::new(HashMap::new()),
    };
    // One driver a process, as `ProcessState` is one.
    ACTIVE
        .set(process)
        .map_err(|_| io::Error::from(io::ErrorKind::AlreadyExists))?;
    Ok(file)
}

fn encoded(frame: ToBroker<'_>) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    frame
        .encode(&mut bytes)
        .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    Ok(bytes)
}

fn errno(error: io::Error) -> Errno {
    match error.raw_os_error() {
        Some(raw) => Errno::from_raw_os_error(raw),
        None => Errno::PIPE,
    }
}

/// The bytes of a `BR_*` command with one 8-byte argument.
fn with_word(command: u32, word: u64, out: &mut Vec<u8>) {
    out.extend_from_slice(&command.to_ne_bytes());
    out.extend_from_slice(&word.to_ne_bytes());
}

fn with_node(command: u32, node: Node, out: &mut Vec<u8>) {
    out.extend_from_slice(&command.to_ne_bytes());
    out.extend_from_slice(&node.ptr.to_ne_bytes());
    out.extend_from_slice(&node.cookie.to_ne_bytes());
}

fn word_at(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(*bytes.get(at..)?.first_chunk()?))
}

/// The positions in `data` of its `BINDER_TYPE_FD` objects, in the order `offsets` lists them.
fn descriptor_objects(data: &[u8], offsets: Offsets<'_>) -> Vec<usize> {
    let is_fd = |at: &usize| {
        let whole = data
            .len()
            .checked_sub(OBJECT_SIZE)
            .is_some_and(|last| *at <= last);
        whole && word_at(data, *at) == Some(binder::BINDER_TYPE_FD)
    };
    let positions = offsets.iter().filter_map(|at| usize::try_from(at).ok());
    positions.filter(is_fd).collect()
}

impl BrokerProcess {
    fn control(&self) -> std::sync::MutexGuard<'_, Channel> {
        self.control.lock().expect("broker control lock poisoned")
    }

    /// Sends `frame` on the process's connection and waits for its answer.
    fn ask<T>(
        &self,
        frame: ToBroker<'_>,
        take: impl FnOnce(FromBroker<'_>) -> T,
    ) -> Result<T, Errno> {
        let mut control = self.control();
        let bytes = encoded(frame).map_err(errno)?;
        control.write(&bytes, &[]).map_err(errno)?;
        control
            .next(|frame, _| take(frame))
            .map_err(|error| errno(broken(error)))
    }

    /// `BINDER_SET_MAX_THREADS`.
    pub(crate) fn set_max_threads(&self, max_threads: u32) -> Result<(), Errno> {
        let bytes = encoded(ToBroker::SetMaxThreads(max_threads)).map_err(errno)?;
        self.control().write(&bytes, &[]).map_err(errno)
    }

    /// `BINDER_SET_CONTEXT_MGR_EXT`, with the `FLAT_BINDER_FLAG_*` of the manager's object.
    pub(crate) fn set_context_manager(&self, flags: u32) -> Result<(), Errno> {
        let status = self.ask(ToBroker::SetContextManager { flags }, |frame| match frame {
            FromBroker::Status(status) => status,
            _ => -(Errno::PROTO.raw_os_error()),
        })?;
        match status {
            0 => Ok(()),
            failed => Err(Errno::from_raw_os_error(-failed)),
        }
    }

    /// `BINDER_GET_NODE_INFO_FOR_REF`: the strong and the weak count behind `handle`.
    pub(crate) fn node_info(&self, handle: u32) -> Result<(u32, u32), Errno> {
        let answer = self.ask(ToBroker::NodeInfoForRef { handle }, |frame| match frame {
            FromBroker::NodeInfo {
                status,
                strong,
                weak,
            } => (status, strong, weak),
            _ => (-(Errno::PROTO.raw_os_error()), 0, 0),
        })?;
        match answer {
            (0, strong, weak) => Ok((strong, weak)),
            (failed, ..) => Err(Errno::from_raw_os_error(-failed)),
        }
    }

    /// What the broker holds, as its text for a person: the driver's binderfs `stats`.
    pub(crate) fn state(&self) -> Result<String, Errno> {
        let answer = self.ask(ToBroker::State, |frame| match frame {
            FromBroker::State { status, text } => {
                (status, String::from_utf8_lossy(text).into_owned())
            }
            _ => (-(Errno::PROTO.raw_os_error()), String::new()),
        })?;
        match answer {
            (0, text) => Ok(text),
            (failed, _) => Err(Errno::from_raw_os_error(-failed)),
        }
    }

    /// The commands of `write` on the process's connection: those of a thread whose locals are
    /// gone, for which a connection of its own would be made and closed for each command.
    ///
    /// # Safety
    ///
    /// As [`write_read`](Self::write_read).
    pub(crate) unsafe fn write_for_ended_thread(&self, write: &[u8]) -> Result<(), Errno> {
        let mut consumed = write.len();
        // SAFETY: the caller's contract.
        unsafe { self.send_commands(None, write, false, &mut consumed) }
    }

    /// `BINDER_THREAD_EXIT`: the thread's connection closes, which is how the broker knows.
    pub(crate) fn thread_exit(&self) {
        let _ = LINK.try_with(|link| link.borrow_mut().take());
    }

    /// A thread's connection: one end of a pair, the other handed to the broker.
    fn link(&self) -> Result<Link, Errno> {
        let (mine, theirs) = UnixStream::pair().map_err(errno)?;
        // No `MSG_NOSIGNAL` on Apple, and std's `socketpair` sets no `SO_NOSIGPIPE`.
        #[cfg(target_vendor = "apple")]
        rustix::net::sockopt::set_socket_nosigpipe(&mine, true)?;
        let bytes = encoded(ToBroker::AddThread).map_err(errno)?;
        self.control()
            .write(&bytes, &[theirs.as_fd()])
            .map_err(errno)?;
        // The broker's copy alone: one it drops unattached ends the wait below with EOF.
        drop(theirs);
        let mut channel = Channel::new(mine);
        let accepted = channel
            .next(|frame, _| frame == FromBroker::ThreadOk)
            .map_err(|error| errno(broken(error)))?;
        if !accepted {
            return Err(Errno::PROTO);
        }
        Ok(Link {
            channel,
            taken: 1,
            pending: Vec::new(),
            unread: None,
            cleared: Vec::new(),
            owed: 0,
            broken: false,
            failed: None,
        })
    }

    /// `BINDER_WRITE_READ`: the commands of `write` to the broker, and, if `read` has room, the
    /// commands the broker has for this thread into it, waiting for the first.
    ///
    /// # Safety
    ///
    /// As [`binder::write_read`]: a `BC_TRANSACTION` or `BC_REPLY` in `write` names memory that
    /// is readable for the sizes it gives. The number in a `BINDER_TYPE_FD` object need not be
    /// open: it is given to `sendmsg` and to nothing else, and one the system refuses fails that
    /// transaction alone, as on the driver.
    pub(crate) unsafe fn write_read(
        &self,
        write: &[u8],
        read: &mut [u8],
        bwr: &mut binder::binder_write_read,
    ) -> Result<(), Errno> {
        let done = LINK.try_with(|slot| {
            let mut slot = slot.borrow_mut();
            // Nothing is started on a connection whose read failed: it goes before a write.
            let failed = slot.as_ref().and_then(|link| link.failed);
            if let Some(error) = failed.filter(|_| !read.is_empty() || has_transaction(write)) {
                if let Some(link) = &mut *slot {
                    // SAFETY: the caller's contract.
                    let _ = unsafe { self.send_threadless(link, write) };
                }
                bwr.write_consumed = write.len() as _;
                lose(&mut slot);
                return Err(read_failure(error));
            }
            let link = match &mut *slot {
                Some(link) => link,
                empty => {
                    let link = self.link()?;
                    // The broker's thread is new: a looper is one again by saying so, as it did.
                    let again = match LOOPER.try_with(Cell::get).unwrap_or(0) {
                        0 => None,
                        binder::BC_REGISTER_LOOPER => Some(ToBroker::RegisterLooper),
                        _ => Some(ToBroker::EnterLooper),
                    };
                    if let Some(again) = again {
                        let again = encoded(again).map_err(errno)?;
                        link.channel.write(&again, &[]).map_err(errno)?;
                    }
                    empty.insert(link)
                }
            };
            let mut consumed = write.len();
            let reads = !read.is_empty();
            // SAFETY: the caller's contract.
            let sent = unsafe { self.send_commands(Some(&mut *link), write, reads, &mut consumed) };
            bwr.write_consumed = consumed as _;
            if let Err(error) = sent {
                if link.broken {
                    lose(&mut slot);
                }
                return Err(error);
            }
            if !read.is_empty() {
                let mut filled = 0;
                match self.receive(link, read, &mut filled) {
                    Ok(()) => {}
                    // What the read was given it keeps, to be acted on: the next call fails.
                    Err(error) if filled > binder::BR_NOOP.to_ne_bytes().len() => {
                        link.failed = Some(error);
                    }
                    // A stream that cannot be read on past a frame.
                    Err(error) => {
                        lose(&mut slot);
                        return Err(read_failure(error));
                    }
                }
                bwr.read_consumed = filled as _;
            }
            Ok(())
        });
        match done {
            Ok(done) => done,
            // The thread's locals, its connection among them, are gone: the process's takes over.
            Err(_) => {
                let mut consumed = write.len();
                // SAFETY: the caller's contract.
                let sent = unsafe { self.send_commands(None, write, false, &mut consumed) };
                bwr.write_consumed = consumed as _;
                sent
            }
        }
    }

    /// Sends `write`'s commands as frames, on the process's connection without a `link`.
    ///
    /// # Safety
    ///
    /// As [`write_read`](Self::write_read).
    unsafe fn send_commands(
        &self,
        mut link: Option<&mut Link>,
        write: &[u8],
        reads: bool,
        consumed: &mut usize,
    ) -> Result<(), Errno> {
        let mut batch = Batch::default();
        // SAFETY: the caller's contract.
        let mut done = unsafe { self.frames_of(&mut link, write, consumed, &mut batch) };
        if let (Ok(()), true, Some(link)) = (&done, reads, &mut link) {
            if wait_is_due(link, &batch) {
                let wait = ToBroker::Wait {
                    consumed: link.taken,
                };
                done = wait.encode(&mut batch.frames).map_err(|_| Errno::INVAL);
            }
        }
        // The frames before a command that failed go all the same: the driver has done those.
        let sent = self.write_batch(link, &mut batch);
        done.and(sent)
    }

    /// The commands of `write` that need no thread, on `link`, whose read failed.
    ///
    /// # Safety
    ///
    /// As [`write_read`](Self::write_read).
    unsafe fn send_threadless(&self, link: &mut Link, write: &[u8]) -> Result<(), Errno> {
        let mut batch = Batch {
            threadless: true,
            ..Batch::default()
        };
        let mut link = Some(link);
        let mut consumed = write.len();
        // SAFETY: the caller's contract.
        let done = unsafe { self.frames_of(&mut link, write, &mut consumed, &mut batch) };
        let sent = self.write_batch(link, &mut batch);
        done.and(sent)
    }

    /// Writes `batch` in one `sendmsg`, on the process's connection without a `link`; empties it.
    fn write_batch(&self, link: Option<&mut Link>, batch: &mut Batch<'_>) -> Result<(), Errno> {
        let (frames, with) = (&mut batch.frames, &batch.descriptors);
        let written = match link {
            // Made after a write of the same call failed: none of it went on the connection.
            Some(_) if batch.lost.is_some() => {
                if batch.lost == Some(true) {
                    self.send_unthreaded(frames, &batch.unthreaded, 0);
                }
                Err(Errno::PIPE)
            }
            Some(link) => {
                let mut sent = 0;
                let written = link.channel.write_frames(frames, with, &mut sent);
                if let Err(error) = &written {
                    let gone = peer_gone(error);
                    if gone {
                        // The broker reads no more of it: a frame sent again overtakes none.
                        self.send_unthreaded(frames, &batch.unthreaded, sent);
                    } else {
                        log::warn!("a write to the broker failed, the thread's calls end: {error}");
                    }
                    batch.lost = Some(gone);
                    // A frame may have gone in part: the stream is past use.
                    link.broken = true;
                }
                // The broker's thread went with the connection: the driver's `EPIPE`, `DeadObject`.
                written.map_err(|_| Errno::PIPE)
            }
            None if frames.is_empty() => Ok(()),
            None => self.control().write(frames, with).map_err(errno),
        };
        batch.frames.clear();
        batch.descriptors.clear();
        batch.unthreaded.clear();
        written
    }

    /// Sends the `unthreaded` frames the broker has not had on the process's connection.
    fn send_unthreaded(&self, frames: &[u8], unthreaded: &[(Range<usize>, bool)], sent: usize) {
        let mut again = Vec::new();
        for (at, free) in unthreaded {
            // A count the socket took part of may have been counted; a `FreeBuffer` twice is once.
            if *free || at.start >= sent {
                again.extend_from_slice(&frames[at.clone()]);
            }
        }
        if again.is_empty() {
            return;
        }
        // Best effort, as `Link::drop`'s: a process connection that fails is the process's end.
        if let Err(error) = self.control().write(&again, &[]) {
            log::warn!(
                "the frames of a lost thread connection did not go on the process's: {error}"
            );
        }
    }

    /// Appends the frames of `write`'s commands to `batch`, written out first where one has fds.
    ///
    /// # Safety
    ///
    /// As [`write_read`](Self::write_read).
    unsafe fn frames_of<'a>(
        &self,
        link: &mut Option<&mut Link>,
        write: &[u8],
        consumed: &mut usize,
        batch: &mut Batch<'a>,
    ) -> Result<(), Errno> {
        let mut rest = write;
        while let Some((command, tail)) = rest.split_first_chunk::<4>() {
            let at = write.len() - rest.len();
            let command = u32::from_ne_bytes(*command);
            let size = ((command >> 16) & 0x3fff) as usize;
            let (argument, tail) = tail.split_at_checked(size).ok_or(Errno::INVAL)?;
            rest = tail;
            let word = || {
                argument
                    .first_chunk::<4>()
                    .map(|word| u32::from_ne_bytes(*word))
            };
            let long = |at: usize| {
                let bytes = argument.get(at..).and_then(|rest| rest.first_chunk::<8>());
                bytes.map(|long| u64::from_ne_bytes(*long))
            };
            let node = || {
                Some(Node {
                    ptr: long(0)?,
                    cookie: long(8)?,
                })
            };
            let kind = unthreaded(command);
            let is_call = matches!(command, binder::BC_TRANSACTION | binder::BC_REPLY);
            if is_call && batch.threadless() {
                continue;
            }
            let frame = match command {
                binder::BC_TRANSACTION | binder::BC_REPLY => {
                    let reply = command == binder::BC_REPLY;
                    let Some(owed) = link.as_deref().map(|link| link.owed) else {
                        return Err(Errno::INVAL);
                    };
                    // Its call came on a connection since lost, and ended with it: none is sent.
                    if let (true, 0, Some(link)) = (reply, owed, &mut *link) {
                        let failed = binder::BR_FAILED_REPLY.to_ne_bytes();
                        link.pending.extend_from_slice(&failed);
                        continue;
                    }
                    let start = batch.frames.len();
                    // SAFETY: the caller's contract.
                    let made = unsafe { transaction(argument, reply, &mut batch.frames) };
                    // A reply goes for it, this one or the failure in its place below.
                    if let (true, Ok(_) | Err(Errno::MSGSIZE), Some(link)) =
                        (reply, &made, &mut *link)
                    {
                        link.owed = owed - 1;
                    }
                    match made {
                        Ok((descriptors, completes, waits)) => {
                            batch.called |= waits;
                            // Descriptors go with the first byte of a write: this frame starts one.
                            if !descriptors.is_empty() {
                                let frame = batch.frames.split_off(start);
                                let flushed = self.write_batch(link.as_deref_mut(), batch);
                                // On a thread's connection, the rest is made as `lost` has it.
                                match flushed {
                                    Err(error) if link.is_none() => return Err(error),
                                    Err(_) => continue,
                                    Ok(()) => {
                                        batch.descriptors = descriptors;
                                        batch.frames.extend_from_slice(&frame);
                                    }
                                }
                            }
                            // A reply without objects: the broker sends nothing for it.
                            if let (true, Some(link)) = (completes, &mut *link) {
                                let complete = binder::BR_TRANSACTION_COMPLETE.to_ne_bytes();
                                link.pending.extend_from_slice(&complete);
                            }
                            continue;
                        }
                        Err(Errno::MSGSIZE) => {
                            // A reply that fails is complete to its thread, as on the driver.
                            let told = if reply {
                                binder::BR_TRANSACTION_COMPLETE
                            } else {
                                binder::BR_FAILED_REPLY
                            };
                            if let Some(link) = link {
                                link.pending.extend_from_slice(&told.to_ne_bytes());
                            }
                            // Its call is still answered, and the thread's call stack is kept.
                            if reply {
                                failed_transaction(&mut batch.frames)?;
                            }
                            continue;
                        }
                        Err(error) => return Err(error),
                    }
                }
                binder::BC_FREE_BUFFER => {
                    let address = long(0).ok_or(Errno::INVAL)? as usize;
                    let lent = self.lent.lock().expect("broker buffer lock poisoned");
                    let mut lent = lent;
                    // An address that was not lent is passed over, as the driver logs and goes on.
                    match lent.remove(&address) {
                        // The memory goes here; the broker held nothing for it to be told of.
                        Some(lent) if lent.buffer == NOTHING_TO_RETURN => continue,
                        Some(lent) => ToBroker::FreeBuffer(lent.buffer),
                        None => continue,
                    }
                }
                binder::BC_INCREFS => ToBroker::IncRefs(word().ok_or(Errno::INVAL)?),
                binder::BC_ACQUIRE => ToBroker::Acquire(word().ok_or(Errno::INVAL)?),
                binder::BC_RELEASE => ToBroker::Release(word().ok_or(Errno::INVAL)?),
                binder::BC_DECREFS => ToBroker::DecRefs(word().ok_or(Errno::INVAL)?),
                binder::BC_INCREFS_DONE => ToBroker::IncRefsDone(node().ok_or(Errno::INVAL)?),
                binder::BC_ACQUIRE_DONE => ToBroker::AcquireDone(node().ok_or(Errno::INVAL)?),
                // No thread connection, no looper: the process's would take these as a violation.
                binder::BC_ENTER_LOOPER | binder::BC_REGISTER_LOOPER | binder::BC_EXIT_LOOPER
                    if link.is_none() =>
                {
                    continue
                }
                binder::BC_ENTER_LOOPER | binder::BC_REGISTER_LOOPER => {
                    let _ = LOOPER.try_with(|looper| looper.set(command));
                    match command {
                        binder::BC_ENTER_LOOPER => ToBroker::EnterLooper,
                        _ => ToBroker::RegisterLooper,
                    }
                }
                binder::BC_EXIT_LOOPER => {
                    let _ = LOOPER.try_with(|looper| looper.set(0));
                    ToBroker::ExitLooper
                }
                // `binder_handle_cookie` is packed: the cookie follows the handle at once.
                binder::BC_REQUEST_DEATH_NOTIFICATION => ToBroker::RequestDeathNotification {
                    handle: word().ok_or(Errno::INVAL)?,
                    cookie: long(4).ok_or(Errno::INVAL)?,
                },
                binder::BC_CLEAR_DEATH_NOTIFICATION => ToBroker::ClearDeathNotification {
                    handle: word().ok_or(Errno::INVAL)?,
                    cookie: long(4).ok_or(Errno::INVAL)?,
                },
                binder::BC_DEAD_BINDER_DONE => ToBroker::DeadBinderDone {
                    cookie: long(0).ok_or(Errno::INVAL)?,
                },
                // No frame for it: the driver's `-EINVAL`, consumed up to it.
                _ => {
                    *consumed = at;
                    return Err(Errno::INVAL);
                }
            };
            // A looper's command still sets `LOOPER` above: a new connection says what it is.
            if kind.is_none() && batch.threadless() {
                continue;
            }
            let start = batch.frames.len();
            frame.encode(&mut batch.frames).map_err(|_| Errno::INVAL)?;
            if let Some(free) = kind {
                batch.unthreaded.push((start..batch.frames.len(), free));
            }
        }
        Ok(())
    }

    /// Fills `read` up to `filled`: `BR_NOOP`, then each frame's command until one ends the read.
    fn receive(&self, link: &mut Link, read: &mut [u8], filled: &mut usize) -> Result<(), Errno> {
        let noop = binder::BR_NOOP.to_ne_bytes();
        let Some(head) = read.first_chunk_mut::<4>() else {
            return Ok(());
        };
        *head = noop;
        *filled = noop.len();
        loop {
            if link.pending.is_empty() {
                let waits = *filled == noop.len();
                let lent = &self.lent;
                let pending = &mut link.pending;
                let unread = &mut link.unread;
                let owed = &mut link.owed;
                let cleared = &mut link.cleared;
                let taken = link.channel.take_if(waits, |delivered| match delivered {
                    Delivered::Whole(frame, descriptors) => {
                        if let FromBroker::ClearDeathNotificationDone { cookie } = &frame {
                            cleared.push(*cookie);
                        }
                        // A call that waits for its reply: this connection owes it one.
                        let waits = |call: &Incoming<'_>| call.flags & binder::TF_ONE_WAY == 0;
                        if matches!(&frame, FromBroker::Transaction(call) if waits(call)) {
                            *owed += 1;
                        }
                        Taken::Command(command(frame, descriptors, lent, pending, unread))
                    }
                    Delivered::Lost(frame) => Taken::Lost(lost(frame, pending)),
                });
                let ends = match taken.map_err(|error| errno(broken(error)))? {
                    Some(Taken::Command(ends)) => {
                        link.taken += 1;
                        ends?
                    }
                    // The read ends, so that the next one sends `Wait` and is given work again.
                    Some(Taken::Lost(answer)) => {
                        link.taken += 1;
                        link.channel.write(&answer?, &[]).map_err(errno)?;
                        true
                    }
                    None => return Ok(()),
                };
                if ends {
                    // The read ends with this command, once it is in.
                    link.give(read, filled);
                    return Ok(());
                }
            }
            if !link.give(read, filled) {
                return Ok(());
            }
        }
    }
}

impl Channel {
    /// Takes the next frame if one has come, or waits for one if `waits`; `None` is no frame.
    fn take_if<T>(
        &mut self,
        waits: bool,
        take: impl FnOnce(Delivered<'_>) -> T,
    ) -> Result<Option<T>, StreamError> {
        loop {
            let decode = |header, body| FromBroker::decode(header, body).map_err(StreamError::Wire);
            match self.inbox.frame()? {
                Some(Frame::Whole(header, body, descriptors)) => {
                    let frame = decode(header, body)?;
                    return Ok(Some(take(Delivered::Whole(frame, descriptors))));
                }
                Some(Frame::Lost(header, body, _)) => {
                    return Ok(Some(take(Delivered::Lost(decode(header, body)?))));
                }
                None => {}
            }
            // The socket is read to wait only: frames sent together have come together.
            if !waits {
                return Ok(None);
            }
            self.inbox.fill(&self.stream, true)?;
        }
    }
}

/// The frames that answer for a lost delivery, as the module says; a lost reply's command to `out`.
fn lost(frame: FromBroker<'_>, out: &mut Vec<u8>) -> Result<Vec<u8>, Errno> {
    let (parcel, reply) = match frame {
        FromBroker::Transaction(parcel) => (parcel, false),
        FromBroker::Reply(parcel) => (parcel, true),
        // No other frame carries descriptors.
        _ => return Err(Errno::PROTO),
    };
    let mut frames = Vec::new();
    if parcel.buffer != NOTHING_TO_RETURN {
        let free = ToBroker::FreeBuffer(parcel.buffer);
        free.encode(&mut frames).map_err(|_| Errno::INVAL)?;
    }
    if reply {
        out.extend_from_slice(&binder::BR_FAILED_REPLY.to_ne_bytes());
    } else if parcel.flags & binder::TF_ONE_WAY == 0 {
        // Not a `BC_REPLY` from above: no `BR_TRANSACTION_COMPLETE` is made for it.
        failed_transaction(&mut frames)?;
    }
    Ok(frames)
}

/// A `TF_STATUS_CODE` reply of `FAILED_TRANSACTION` to `out`: its caller's `BR_FAILED_REPLY`.
fn failed_transaction(out: &mut Vec<u8>) -> Result<(), Errno> {
    let status = i32::from(StatusCode::FailedTransaction).to_ne_bytes();
    let failed = Outgoing {
        handle: 0,
        code: 0,
        flags: binder::TF_STATUS_CODE,
        data: &status,
        offsets: Offsets::EMPTY,
        fd_count: 0,
    };
    ToBroker::Reply(failed)
        .encode(out)
        .map_err(|_| Errno::INVAL)
}

/// Appends to `out` the `BR_*` command `frame` stands for. `Ok(true)` if a read ends with it.
fn command(
    frame: FromBroker<'_>,
    descriptors: Vec<OwnedFd>,
    lent: &Mutex<HashMap<usize, Lent>>,
    out: &mut Vec<u8>,
    unread: &mut Option<Unread>,
) -> Result<bool, Errno> {
    let plain = |command: u32, out: &mut Vec<u8>| out.extend_from_slice(&command.to_ne_bytes());
    match frame {
        FromBroker::TransactionComplete => plain(binder::BR_TRANSACTION_COMPLETE, out),
        FromBroker::DeadReply => plain(binder::BR_DEAD_REPLY, out),
        FromBroker::FailedReply => plain(binder::BR_FAILED_REPLY, out),
        FromBroker::SpawnLooper => plain(binder::BR_SPAWN_LOOPER, out),
        FromBroker::Error(status) => {
            plain(binder::BR_ERROR, out);
            out.extend_from_slice(&status.to_ne_bytes());
        }
        FromBroker::IncRefs(node) => with_node(binder::BR_INCREFS, node, out),
        FromBroker::Acquire(node) => with_node(binder::BR_ACQUIRE, node, out),
        FromBroker::Release(node) => with_node(binder::BR_RELEASE, node, out),
        FromBroker::DecRefs(node) => with_node(binder::BR_DECREFS, node, out),
        FromBroker::DeadBinder { cookie } => {
            with_word(binder::BR_DEAD_BINDER, cookie, out);
            return Ok(true);
        }
        FromBroker::ClearDeathNotificationDone { cookie } => {
            with_word(binder::BR_CLEAR_DEATH_NOTIFICATION_DONE, cookie, out);
        }
        FromBroker::Transaction(parcel) => {
            *unread = Some(delivery(
                binder::BR_TRANSACTION,
                parcel,
                descriptors,
                lent,
                out,
            ));
            return Ok(true);
        }
        FromBroker::Reply(parcel) => {
            *unread = Some(delivery(binder::BR_REPLY, parcel, descriptors, lent, out));
            return Ok(true);
        }
        // Answers of the process's connection have no place on a thread's.
        FromBroker::HelloOk { .. }
        | FromBroker::ThreadOk
        | FromBroker::Status(_)
        | FromBroker::NodeInfo { .. }
        | FromBroker::State { .. } => return Err(Errno::PROTO),
    }
    Ok(false)
}

/// A delivered parcel into memory of its own and its `BR_*` to `out`; what stays the link's.
fn delivery(
    command: u32,
    parcel: Incoming<'_>,
    mut descriptors: Vec<OwnedFd>,
    lent: &Mutex<HashMap<usize, Lent>>,
    out: &mut Vec<u8>,
) -> Unread {
    let offsets = parcel.offsets.as_le_bytes();
    let offsets_at = parcel.data.len().next_multiple_of(8);
    // In words, aligned as the driver's buffer; never empty, so each has an address to free by.
    let mut words = vec![0u64; ((offsets_at + offsets.len()) / 8).max(1)];
    let address = words.as_mut_ptr() as usize;
    {
        // SAFETY: `8 * len` initialised bytes, unmoved until `BC_FREE_BUFFER` removes its `Lent`.
        let bytes = unsafe { std::slice::from_raw_parts_mut(address as *mut u8, words.len() * 8) };
        bytes[..parcel.data.len()].copy_from_slice(parcel.data);
        // Each descriptor object gets its descriptor's number here; one with no object closes.
        let objects = descriptor_objects(parcel.data, parcel.offsets);
        descriptors.truncate(objects.len());
        for (at, descriptor) in objects.into_iter().zip(&descriptors) {
            let number = descriptor.as_raw_fd() as u32;
            bytes[at + 8..at + 16].copy_from_slice(&u64::from(number).to_le_bytes());
        }
        // The offsets are words of the host for the code above, little-endian on the wire.
        for (word, offset) in bytes[offsets_at..]
            .chunks_exact_mut(8)
            .zip(parcel.offsets.iter())
        {
            word.copy_from_slice(&offset.to_ne_bytes());
        }
    }
    let lending = Lent {
        buffer: parcel.buffer,
        _words: words,
    };
    lent.lock()
        .expect("broker buffer lock poisoned")
        .insert(address, lending);
    let mut data = TransactionData::default();
    data.set_target_ptr(parcel.target.ptr);
    data.cookie = parcel.target.cookie;
    data.code = parcel.code;
    data.flags = parcel.flags;
    data.sender_pid = parcel.sender_pid;
    data.sender_euid = parcel.sender_euid;
    data.data_size = parcel.data.len() as _;
    data.offsets_size = offsets.len() as _;
    data.buffer = address as _;
    data.offsets = (address + offsets_at) as _;
    out.extend_from_slice(&command.to_ne_bytes());
    out.extend_from_slice(&data.to_bytes());
    Unread {
        address,
        descriptors,
        bytes: out.len(),
    }
}

/// Appends a described transaction's frame to `out`; its descriptors, or `EMSGSIZE` and no frame.
///
/// # Safety
///
/// The data and the offsets it names are readable for their sizes while the call lasts. The
/// numbers in its `BINDER_TYPE_FD` objects need not be open: they are given to the `sendmsg` of
/// the frame within `'a` and to nothing else, which refuses one that is not.
unsafe fn transaction<'a>(
    argument: &[u8],
    reply: bool,
    out: &mut Vec<u8>,
) -> Result<(Vec<BorrowedFd<'a>>, bool, bool), Errno> {
    let bytes = argument
        .first_chunk::<{ TransactionData::SIZE }>()
        .ok_or(Errno::INVAL)?;
    let described = TransactionData::from_bytes(bytes);
    let handle = u32::from_ne_bytes(bytes_at(bytes, 0));
    let slice = |address: u64, len: u64| -> &[u8] {
        if len == 0 {
            return &[];
        }
        // SAFETY: the caller's contract: readable for `len` bytes while this call lasts.
        unsafe { std::slice::from_raw_parts(address as usize as *const u8, len as usize) }
    };
    let data = slice(described.buffer, described.data_size);
    // The offsets are host words in memory and little-endian in the frame.
    let listed = slice(described.offsets, described.offsets_size);
    let listed: Vec<u8> = listed
        .chunks_exact(8)
        .flat_map(|word| u64::from_ne_bytes(*word.first_chunk().unwrap_or(&[0; 8])).to_le_bytes())
        .collect();
    let offsets = Offsets::from_le_bytes(&listed).ok_or(Errno::INVAL)?;
    let numbers = descriptor_objects(data, offsets).into_iter();
    let numbers: Vec<i32> = numbers
        .filter_map(|at| word_at(data, at + 8))
        .map(|number| number as i32)
        .collect();
    // A negative number names no descriptor: none is borrowed, and the frame goes marked.
    let refused = numbers.iter().any(|number| *number < 0);
    let descriptors: Vec<BorrowedFd<'a>> = numbers
        .iter()
        .filter(|_| !refused)
        // SAFETY: not -1, and only a number for `sendmsg`, which refuses one that is not open.
        .map(|number| unsafe { BorrowedFd::borrow_raw(*number) })
        .collect();
    // A reply with objects is told of them, then that it was taken: it waits for the broker's word.
    let asks = reply && !offsets.is_empty();
    let asked = if asks { REPLY_WANTS_COMPLETE } else { 0 };
    let parcel = Outgoing {
        handle: if reply { 0 } else { handle },
        code: described.code,
        flags: described.flags | asked,
        data,
        offsets,
        fd_count: u16::try_from(numbers.len()).map_err(|_| Errno::MSGSIZE)?,
    };
    let frame = if reply {
        ToBroker::Reply(parcel)
    } else {
        ToBroker::Transaction(parcel)
    };
    let before = out.len();
    if frame.encode(out).is_err() {
        out.truncate(before);
        return Err(Errno::MSGSIZE);
    }
    if refused {
        log::warn!("a transaction goes without its file descriptors and fails: one is negative");
        strip(&mut out[before..]);
    }
    let waits = !reply && described.flags & binder::TF_ONE_WAY == 0;
    Ok((descriptors, reply && !asks, waits))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    /// A process on one end of `ours`, with no broker behind the other.
    fn process(ours: UnixStream) -> BrokerProcess {
        BrokerProcess {
            control: Mutex::new(Channel::new(ours)),
            lent: Mutex::new(HashMap::new()),
        }
    }

    /// The broker drops a thread's `AddThread` socket unattached: its wait for `ThreadOk` fails.
    #[test]
    fn a_thread_connection_the_broker_drops_ends_the_wait_for_it() {
        let (ours, broker) = UnixStream::pair().unwrap();
        let process = process(ours);
        let (linked, done) = mpsc::channel();
        let linking = std::thread::spawn(move || {
            let _ = linked.send(process.link().map(|_| ()));
            process
        });
        let mut inbox = Inbox::new();
        let descriptors = loop {
            if let Some(Frame::Whole(_, _, descriptors)) = inbox.frame().unwrap() {
                break descriptors;
            }
            inbox.fill(&broker, true).unwrap();
        };
        assert_eq!(
            descriptors.len(),
            1,
            "AddThread carries the thread's socket"
        );
        drop(descriptors);
        let ended = done.recv_timeout(Duration::from_secs(10));
        assert_eq!(ended, Ok(Err(Errno::PIPE)), "the wait for ThreadOk ends");
        drop(linking.join().unwrap());
        drop(broker);
    }

    /// With no thread connection, a looper's commands stay off the process's connection.
    #[test]
    fn commands_without_a_thread_connection_leave_out_the_loopers() {
        let (ours, broker) = UnixStream::pair().unwrap();
        let process = process(ours);
        let mut write = Vec::new();
        write.extend_from_slice(&binder::BC_EXIT_LOOPER.to_ne_bytes());
        write.extend_from_slice(&binder::BC_INCREFS_DONE.to_ne_bytes());
        write.extend_from_slice(&7u64.to_ne_bytes());
        write.extend_from_slice(&8u64.to_ne_bytes());
        write.extend_from_slice(&binder::BC_REGISTER_LOOPER.to_ne_bytes());
        let mut consumed = write.len();
        // SAFETY: no transaction among the commands: nothing is read through an address.
        unsafe { process.send_commands(None, &write, false, &mut consumed) }.unwrap();
        assert_eq!(consumed, write.len());
        let mut inbox = Inbox::new();
        assert!(inbox.fill(&broker, false).unwrap());
        let Some(Frame::Whole(header, body, _)) = inbox.frame().unwrap() else {
            panic!("a frame");
        };
        let done = ToBroker::decode(header, body).unwrap();
        assert_eq!(done, ToBroker::IncRefsDone(Node { ptr: 7, cookie: 8 }));
        assert!(inbox.frame().unwrap().is_none(), "nothing else");
        assert!(!inbox.fill(&broker, false).unwrap(), "nothing else");
    }

    /// `BC_INCREFS` of `handle`, as a write buffer.
    fn increfs(handle: u32) -> Vec<u8> {
        let mut write = binder::BC_INCREFS.to_ne_bytes().to_vec();
        write.extend_from_slice(&handle.to_ne_bytes());
        write
    }

    /// [`BrokerProcess::receive`], and how much of `read` it filled.
    fn received(process: &BrokerProcess, link: &mut Link, read: &mut [u8]) -> Result<usize, Errno> {
        let mut filled = 0;
        process.receive(link, read, &mut filled).map(|()| filled)
    }

    /// Closes as the broker does, by shutdown: a child forked meanwhile holds a copy until `exec`.
    fn hang_up(stream: UnixStream) {
        let _ = stream.shutdown(std::net::Shutdown::Both);
    }

    /// The next frame of `inbox`, read from `stream` as it comes.
    fn next_frame(inbox: &mut Inbox, stream: &UnixStream) -> (Vec<u8>, Vec<OwnedFd>) {
        loop {
            match inbox.frame().unwrap() {
                Some(Frame::Whole(header, body, descriptors)) => {
                    let mut frame = Vec::new();
                    let decoded = ToBroker::decode(header, body).unwrap();
                    decoded.encode(&mut frame).unwrap();
                    return (frame, descriptors);
                }
                Some(lost @ Frame::Lost(..)) => panic!("{lost:?}"),
                None => {}
            }
            let came = inbox.fill(stream, true).unwrap();
            assert!(came, "no frame within the timeout");
        }
    }

    /// A reply too large for a frame is complete to its thread, answers its call, and the rest go.
    #[test]
    fn a_reply_too_large_for_a_frame_answers_its_call_and_the_commands_after_it_go() {
        let (ours, _broker) = UnixStream::pair().unwrap();
        let process = process(ours);
        let (mine, theirs) = UnixStream::pair().unwrap();
        theirs
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut link = Link {
            channel: Channel::new(mine),
            taken: 1,
            pending: Vec::new(),
            unread: None,
            cleared: Vec::new(),
            owed: 1,
            broken: false,
            failed: None,
        };
        let data = vec![0u8; rsbinder_broker::wire::MAX_BODY];
        let mut described = TransactionData::default();
        described.data_size = data.len() as _;
        described.buffer = data.as_ptr() as _;
        let mut write = binder::BC_REPLY.to_ne_bytes().to_vec();
        write.extend_from_slice(&described.to_bytes());
        write.extend_from_slice(&increfs(3));
        let mut consumed = write.len();
        // SAFETY: the reply names `data`, readable for its size, and no descriptor.
        unsafe { process.send_commands(Some(&mut link), &write, false, &mut consumed) }.unwrap();
        assert_eq!(consumed, write.len());
        assert_eq!(link.pending, binder::BR_TRANSACTION_COMPLETE.to_ne_bytes());
        let mut inbox = Inbox::new();
        let mut failed = Vec::new();
        failed_transaction(&mut failed).unwrap();
        let (answer, _) = next_frame(&mut inbox, &theirs);
        assert_eq!(answer, failed, "its call is answered");
        let mut incref = Vec::new();
        ToBroker::IncRefs(3).encode(&mut incref).unwrap();
        let (next, _) = next_frame(&mut inbox, &theirs);
        assert_eq!(next, incref, "the next command goes");
    }

    /// A transaction whose descriptor is refused goes marked without it; the connection stays.
    #[test]
    fn a_transaction_with_a_descriptor_that_is_not_open_goes_without_it() {
        goes_without_its_descriptor(i32::MAX as u32);
    }

    /// A negative number is borrowed for no `sendmsg`: the transaction goes marked all the same.
    #[test]
    fn a_transaction_with_a_negative_descriptor_number_goes_without_it() {
        goes_without_its_descriptor(u32::MAX);
    }

    /// Sends a transaction with one `binder_fd_object` of `number`, which no process has open.
    fn goes_without_its_descriptor(number: u32) {
        let (ours, _broker) = UnixStream::pair().unwrap();
        let process = process(ours);
        let (mine, theirs) = UnixStream::pair().unwrap();
        theirs
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut link = Link {
            channel: Channel::new(mine),
            taken: 1,
            pending: Vec::new(),
            unread: None,
            cleared: Vec::new(),
            owed: 0,
            broken: false,
            failed: None,
        };
        let mut data = binder::BINDER_TYPE_FD.to_ne_bytes().to_vec();
        data.extend_from_slice(&0u32.to_ne_bytes());
        data.extend_from_slice(&u64::from(number).to_ne_bytes());
        data.extend_from_slice(&0u64.to_ne_bytes());
        let offsets = [0u64];
        let mut described = TransactionData::default();
        described.set_target_handle(1);
        described.code = 9;
        described.data_size = data.len() as _;
        described.offsets_size = 8;
        described.buffer = data.as_ptr() as _;
        described.offsets = offsets.as_ptr() as _;
        let mut write = binder::BC_TRANSACTION.to_ne_bytes().to_vec();
        write.extend_from_slice(&described.to_bytes());
        write.extend_from_slice(&increfs(3));
        let mut consumed = write.len();
        // SAFETY: the data and offsets are readable; the number is only given to `sendmsg`.
        unsafe { process.send_commands(Some(&mut link), &write, false, &mut consumed) }.unwrap();
        assert_eq!(consumed, write.len());
        assert!(!link.broken, "the connection stays");
        let mut inbox = Inbox::new();
        let call = loop {
            match inbox.frame().unwrap() {
                Some(Frame::Lost(header, body, true)) => {
                    match ToBroker::decode(header, body).unwrap() {
                        ToBroker::Transaction(call) => break (call.code, call.fd_count),
                        other => panic!("{other:?}"),
                    }
                }
                Some(other) => panic!("{other:?}"),
                None => assert!(inbox.fill(&theirs, true).unwrap()),
            }
        };
        assert_eq!(
            call,
            (9, 1),
            "the broker is given it as lost, to fail alone"
        );
        let mut incref = Vec::new();
        ToBroker::IncRefs(3).encode(&mut incref).unwrap();
        assert_eq!(next_frame(&mut inbox, &theirs).0, incref);
    }

    /// A closed connection fails the write and is counted; the next call's says it is a looper's.
    #[test]
    fn a_thread_whose_write_failed_loses_its_connection_and_the_next_call_makes_one() {
        let (ours, broker) = UnixStream::pair().unwrap();
        let limit = Some(Duration::from_secs(10));
        broker.set_read_timeout(limit).unwrap();
        let process = process(ours);
        let (ask, asked) = mpsc::channel::<u32>();
        let (answer, answered) = mpsc::channel();
        let calling = std::thread::spawn(move || {
            for handle in asked {
                let mut bwr = binder::binder_write_read {
                    write_size: 0,
                    write_consumed: 0,
                    write_buffer: 0,
                    read_size: 0,
                    read_consumed: 0,
                    read_buffer: 0,
                };
                let mut write = increfs(handle);
                if handle == 1 {
                    write.extend_from_slice(&binder::BC_ENTER_LOOPER.to_ne_bytes());
                }
                // SAFETY: no transaction among the commands: nothing is read through an address.
                let wrote = unsafe { process.write_read(&write, &mut [], &mut bwr) };
                let consumed = bwr.write_consumed as usize == write.len();
                let _ = answer.send((wrote, consumed, connections_lost()));
            }
        });
        let mut control = Inbox::new();
        let thread_ok = || {
            let mut frame = Vec::new();
            FromBroker::ThreadOk.encode(&mut frame).unwrap();
            frame
        };
        let accept = |control: &mut Inbox| {
            let (_, mut descriptors) = next_frame(control, &broker);
            let thread = UnixStream::from(descriptors.pop().expect("the thread's socket"));
            thread.set_read_timeout(limit).unwrap();
            send(&thread, &thread_ok(), &[], true).unwrap();
            thread
        };
        let incref = |handle| {
            let mut frame = Vec::new();
            ToBroker::IncRefs(handle).encode(&mut frame).unwrap();
            frame
        };
        let answer = || answered.recv_timeout(Duration::from_secs(10)).unwrap();
        let enter = {
            let mut frame = Vec::new();
            ToBroker::EnterLooper.encode(&mut frame).unwrap();
            frame
        };
        ask.send(1).unwrap();
        let first = accept(&mut control);
        assert_eq!(answer(), (Ok(()), true, 0));
        let mut inbox = Inbox::new();
        assert_eq!(next_frame(&mut inbox, &first).0, incref(1));
        assert_eq!(next_frame(&mut inbox, &first).0, enter);
        hang_up(first);
        ask.send(2).unwrap();
        let failed = (Err(Errno::PIPE), true, 1);
        assert_eq!(answer(), failed, "the call fails");
        let again = next_frame(&mut control, &broker).0;
        assert_eq!(
            again,
            incref(2),
            "its count goes on the process's connection"
        );
        ask.send(3).unwrap();
        let (_, descriptors) = next_frame(&mut control, &broker);
        drop(descriptors);
        let unmade = (Err(Errno::PIPE), false, 1);
        assert_eq!(answer(), unmade, "a connection not made is none lost");
        ask.send(4).unwrap();
        let fourth = accept(&mut control);
        assert_eq!(answer(), (Ok(()), true, 1));
        let mut inbox = Inbox::new();
        assert_eq!(next_frame(&mut inbox, &fourth).0, enter, "a looper again");
        assert_eq!(next_frame(&mut inbox, &fourth).0, incref(4));
        drop(ask);
        calling.join().unwrap();
    }

    /// What needs no thread goes on the process's connection, from before a call and after it.
    #[test]
    fn a_write_the_lost_connection_refuses_sends_what_needs_no_thread_on_the_process_connection() {
        let (ours, broker) = UnixStream::pair().unwrap();
        broker
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let process = process(ours);
        let address = 0x1000;
        let lent = Lent {
            buffer: 5,
            _words: Vec::new(),
        };
        process.lent.lock().unwrap().insert(address, lent);
        let (mine, theirs) = UnixStream::pair().unwrap();
        hang_up(theirs);
        let mut link = Link {
            channel: Channel::new(mine),
            taken: 1,
            pending: Vec::new(),
            unread: None,
            cleared: Vec::new(),
            owed: 0,
            broken: false,
            failed: None,
        };
        let mut write = binder::BC_FREE_BUFFER.to_ne_bytes().to_vec();
        write.extend_from_slice(&(address as u64).to_ne_bytes());
        write.extend_from_slice(&binder::BC_REQUEST_DEATH_NOTIFICATION.to_ne_bytes());
        write.extend_from_slice(&4u32.to_ne_bytes());
        write.extend_from_slice(&9u64.to_ne_bytes());
        write.extend_from_slice(&increfs(3));
        // A call with a descriptor: the frames before it are written first, and that write fails.
        let mut data = binder::BINDER_TYPE_FD.to_ne_bytes().to_vec();
        data.extend_from_slice(&0u32.to_ne_bytes());
        data.extend_from_slice(&(broker.as_raw_fd() as u64).to_ne_bytes());
        data.extend_from_slice(&0u64.to_ne_bytes());
        let offsets = [0u64];
        let mut described = TransactionData::default();
        described.set_target_handle(1);
        described.data_size = data.len() as _;
        described.offsets_size = 8;
        described.buffer = data.as_ptr() as _;
        described.offsets = offsets.as_ptr() as _;
        write.extend_from_slice(&binder::BC_TRANSACTION.to_ne_bytes());
        write.extend_from_slice(&described.to_bytes());
        write.extend_from_slice(&binder::BC_RELEASE.to_ne_bytes());
        write.extend_from_slice(&6u32.to_ne_bytes());
        write.extend_from_slice(&binder::BC_ENTER_LOOPER.to_ne_bytes());
        let mut consumed = write.len();
        // SAFETY: the call's data and offsets are readable; its number is only given to `sendmsg`.
        let sent = unsafe { process.send_commands(Some(&mut link), &write, true, &mut consumed) };
        assert_eq!(sent, Err(Errno::PIPE));
        assert_eq!(consumed, write.len());
        assert!(link.broken);
        let mut control = Inbox::new();
        let expected = [
            ToBroker::FreeBuffer(5),
            ToBroker::RequestDeathNotification {
                handle: 4,
                cookie: 9,
            },
            ToBroker::IncRefs(3),
            // After the call, which is dropped with the looper's command and the read's `Wait`.
            ToBroker::Release(6),
        ];
        for frame in expected {
            assert_eq!(next_frame(&mut control, &broker).0, frame_to(frame));
        }
        assert!(matches!(control.frame(), Ok(None)));
        assert!(!control.fill(&broker, false).unwrap(), "nothing else");
        let looper = LOOPER.with(Cell::get);
        assert_eq!(
            looper,
            binder::BC_ENTER_LOOPER,
            "a new connection says it is a looper"
        );
    }

    /// Of a write the socket took part of, a count it took any of stays; a `FreeBuffer` goes.
    #[test]
    fn a_count_the_socket_took_part_of_is_not_sent_again_and_a_free_buffer_is() {
        let (ours, broker) = UnixStream::pair().unwrap();
        broker
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let process = process(ours);
        let mut frames = Vec::new();
        let mut spans = Vec::new();
        let made = [
            (binder::BC_FREE_BUFFER, ToBroker::FreeBuffer(5)),
            (binder::BC_INCREFS, ToBroker::IncRefs(1)),
            (binder::BC_RELEASE, ToBroker::Release(2)),
        ];
        for (command, frame) in made {
            let start = frames.len();
            frame.encode(&mut frames).unwrap();
            let free = unthreaded(command).expect("a command that needs no thread");
            spans.push((start..frames.len(), free));
        }
        // The socket took the first two frames, and none of the third.
        let sent = spans[2].0.start;
        process.send_unthreaded(&frames, &spans, sent);
        let mut control = Inbox::new();
        let free = frame_to(ToBroker::FreeBuffer(5));
        assert_eq!(next_frame(&mut control, &broker).0, free);
        let release = frame_to(ToBroker::Release(2));
        assert_eq!(next_frame(&mut control, &broker).0, release);
        assert!(matches!(control.frame(), Ok(None)));
        assert!(!control.fill(&broker, false).unwrap(), "nothing else");
    }

    /// What a `BINDER_WRITE_READ` came to, what it read, and the thread's lost connections.
    type Did = (Result<(), Errno>, Vec<u8>, u64);

    /// A thread that makes each `BINDER_WRITE_READ` asked of it: its commands, whether it reads.
    fn caller(process: BrokerProcess) -> (mpsc::Sender<(Vec<u8>, bool)>, mpsc::Receiver<Did>) {
        let (ask, asked) = mpsc::channel::<(Vec<u8>, bool)>();
        let (answer, answered) = mpsc::channel();
        std::thread::spawn(move || {
            for (write, reads) in asked {
                let mut bwr = binder::binder_write_read {
                    write_size: 0,
                    write_consumed: 0,
                    write_buffer: 0,
                    read_size: 0,
                    read_consumed: 0,
                    read_buffer: 0,
                };
                let mut read = [0u8; 256];
                let room = if reads { &mut read[..] } else { &mut [] };
                // SAFETY: the transactions among the commands name no data and no descriptor.
                let did = unsafe { process.write_read(&write, room, &mut bwr) };
                let read = read[..bwr.read_consumed as usize].to_vec();
                let _ = answer.send((did, read, connections_lost()));
            }
        });
        (ask, answered)
    }

    /// Takes the connection a thread of the process on `broker` sends for itself.
    fn accept(control: &mut Inbox, broker: &UnixStream) -> UnixStream {
        let (_, mut descriptors) = next_frame(control, broker);
        let thread = UnixStream::from(descriptors.pop().expect("the thread's socket"));
        let limit = Some(Duration::from_secs(10));
        thread.set_read_timeout(limit).unwrap();
        let mut ok = Vec::new();
        FromBroker::ThreadOk.encode(&mut ok).unwrap();
        send(&thread, &ok, &[], true).unwrap();
        thread
    }

    /// `BC_REPLY` with no data, as a write buffer.
    fn empty_reply() -> Vec<u8> {
        let mut write = binder::BC_REPLY.to_ne_bytes().to_vec();
        write.extend_from_slice(&TransactionData::default().to_bytes());
        write
    }

    fn frame_to(frame: ToBroker<'_>) -> Vec<u8> {
        let mut bytes = Vec::new();
        frame.encode(&mut bytes).unwrap();
        bytes
    }

    /// A reply to a call of a lost connection is `BR_FAILED_REPLY` to its thread, and is not sent.
    #[test]
    fn a_reply_to_a_call_of_a_lost_connection_is_refused_and_not_sent() {
        let (ours, broker) = UnixStream::pair().unwrap();
        broker
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let (ask, answered) = caller(process(ours));
        let answer = || answered.recv_timeout(Duration::from_secs(10)).unwrap();
        let mut control = Inbox::new();
        let call = Incoming {
            buffer: NOTHING_TO_RETURN,
            target: Node { ptr: 0, cookie: 0 },
            code: 1,
            flags: 0,
            sender_pid: 0,
            sender_euid: 0,
            data: &[],
            offsets: Offsets::EMPTY,
            fd_count: 0,
        };
        let mut delivered = Vec::new();
        FromBroker::Transaction(call)
            .encode(&mut delivered)
            .unwrap();
        let word = |at: usize, read: &[u8]| word_at(read, at);
        let reply = frame_to(ToBroker::Reply(Outgoing {
            handle: 0,
            code: 0,
            flags: 0,
            data: &[],
            offsets: Offsets::EMPTY,
            fd_count: 0,
        }));

        // A call comes on the first connection, and its reply goes on it.
        ask.send((Vec::new(), true)).unwrap();
        let first = accept(&mut control, &broker);
        send(&first, &delivered, &[], true).unwrap();
        let (did, read, _) = answer();
        assert_eq!(
            (did, word(4, &read)),
            (Ok(()), Some(binder::BR_TRANSACTION))
        );
        ask.send((empty_reply(), true)).unwrap();
        let (did, read, _) = answer();
        assert_eq!(did, Ok(()));
        assert_eq!(word(4, &read), Some(binder::BR_TRANSACTION_COMPLETE));
        let mut inbox = Inbox::new();
        let mut sent = next_frame(&mut inbox, &first).0;
        // The read that took the call said it waits, unless the call had come by then.
        if sent == frame_to(ToBroker::Wait { consumed: 1 }) {
            sent = next_frame(&mut inbox, &first).0;
        }
        assert_eq!(sent, reply, "the reply goes");

        // A second call comes, and the connection is lost before its reply.
        send(&first, &delivered, &[], true).unwrap();
        ask.send((Vec::new(), true)).unwrap();
        let (did, read, _) = answer();
        assert_eq!(
            (did, word(4, &read)),
            (Ok(()), Some(binder::BR_TRANSACTION))
        );
        hang_up(first);
        ask.send((increfs(2), false)).unwrap();
        assert_eq!(answer(), (Err(Errno::PIPE), Vec::new(), 1));
        let again = next_frame(&mut control, &broker).0;
        assert_eq!(
            again,
            frame_to(ToBroker::IncRefs(2)),
            "on the process's connection"
        );

        // The reply makes a connection, on which nothing of it is sent.
        let mut write = empty_reply();
        write.extend_from_slice(&increfs(3));
        ask.send((write, true)).unwrap();
        let second = accept(&mut control, &broker);
        let (did, read, lost) = answer();
        assert_eq!((did, lost), (Ok(()), 1));
        let mut refused = binder::BR_NOOP.to_ne_bytes().to_vec();
        refused.extend_from_slice(&binder::BR_FAILED_REPLY.to_ne_bytes());
        assert_eq!(read, refused, "the reply is refused to its thread");
        let mut inbox = Inbox::new();
        assert_eq!(
            next_frame(&mut inbox, &second).0,
            frame_to(ToBroker::IncRefs(3)),
            "no reply on the new connection"
        );
    }

    /// What a write no wait follows made for its reply is dropped; a wait's read takes its own.
    #[test]
    fn what_a_write_no_wait_follows_made_for_its_reply_is_dropped() {
        let (ours, broker) = UnixStream::pair().unwrap();
        broker
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let process = process(ours);
        let (answer, answered) = mpsc::channel();
        std::thread::spawn(move || {
            let turn = |write: &[u8], reads: bool| {
                let mut bwr = binder::binder_write_read {
                    write_size: 0,
                    write_consumed: 0,
                    write_buffer: 0,
                    read_size: 0,
                    read_consumed: 0,
                    read_buffer: 0,
                };
                let mut read = [0u8; 256];
                let room = if reads { &mut read[..] } else { &mut [] };
                // SAFETY: the reply among the commands names no data and no descriptor.
                let did = unsafe { process.write_read(write, room, &mut bwr) };
                (did, read[..bwr.read_consumed as usize].to_vec())
            };
            // A flush inside a wait: the read of the wait takes what the flush made.
            let (flushed, _) = turn(&empty_reply(), false);
            let _ = answer.send((flushed, turn(&[], true)));
            // The flush after a wait that failed: no read takes what it made.
            let (flushed, _) = unwaited(|| turn(&empty_reply(), false));
            let _ = answer.send((flushed, turn(&[], true)));
        });
        let mut control = Inbox::new();
        let thread = accept(&mut control, &broker);
        let answer = || answered.recv_timeout(Duration::from_secs(10)).unwrap();
        let (flushed, (did, read)) = answer();
        assert_eq!((flushed, did, read.len()), (Ok(()), Ok(()), 8));
        assert_eq!(word_at(&read, 4), Some(binder::BR_FAILED_REPLY));
        // The read after the dropped one waits for the broker, and brings what it sends alone.
        let mut spawn = Vec::new();
        FromBroker::SpawnLooper.encode(&mut spawn).unwrap();
        send(&thread, &spawn, &[], true).unwrap();
        let (flushed, (did, read)) = answer();
        assert_eq!((flushed, did, read.len()), (Ok(()), Ok(()), 8));
        assert_eq!(word_at(&read, 4), Some(binder::BR_SPAWN_LOOPER));
    }

    /// A thread the broker asked for registers again on the connection made after a lost one.
    #[test]
    fn a_registered_looper_registers_again_on_a_new_connection() {
        let (ours, broker) = UnixStream::pair().unwrap();
        broker
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let (ask, answered) = caller(process(ours));
        let answer = || answered.recv_timeout(Duration::from_secs(10)).unwrap();
        let mut control = Inbox::new();
        let register = binder::BC_REGISTER_LOOPER.to_ne_bytes().to_vec();
        ask.send((register, false)).unwrap();
        let first = accept(&mut control, &broker);
        assert_eq!(answer(), (Ok(()), Vec::new(), 0));
        // Closed with the thread's `RegisterLooper` unread, as a broker that cannot wait on it.
        hang_up(first);
        ask.send((increfs(2), false)).unwrap();
        assert_eq!(answer(), (Err(Errno::PIPE), Vec::new(), 1));
        let again = next_frame(&mut control, &broker).0;
        assert_eq!(
            again,
            frame_to(ToBroker::IncRefs(2)),
            "on the process's connection"
        );
        ask.send((increfs(3), false)).unwrap();
        let second = accept(&mut control, &broker);
        assert_eq!(answer(), (Ok(()), Vec::new(), 1));
        let mut inbox = Inbox::new();
        assert_eq!(
            next_frame(&mut inbox, &second).0,
            frame_to(ToBroker::RegisterLooper)
        );
        assert_eq!(
            next_frame(&mut inbox, &second).0,
            frame_to(ToBroker::IncRefs(3))
        );
    }

    /// A frame that has no place on a thread's connection costs the connection: `EPIPE`.
    #[test]
    fn a_read_that_fails_is_a_lost_connection_and_epipe() {
        let (ours, broker) = UnixStream::pair().unwrap();
        broker
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let (ask, answered) = caller(process(ours));
        let mut control = Inbox::new();
        ask.send((Vec::new(), true)).unwrap();
        let first = accept(&mut control, &broker);
        let mut ok = Vec::new();
        FromBroker::ThreadOk.encode(&mut ok).unwrap();
        send(&first, &ok, &[], true).unwrap();
        let did = answered.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(did, (Err(Errno::PIPE), Vec::new(), 1));
    }

    /// A read keeps the commands it was given before it failed; the next read loses the connection.
    #[test]
    fn a_read_that_fails_after_commands_gives_them_and_the_next_call_fails() {
        let mut last = increfs(3);
        last.extend_from_slice(&binder::BC_ENTER_LOOPER.to_ne_bytes());
        after_a_read_that_failed(last, true, false);
    }

    /// After such a read, a write that holds a call loses the connection though it reads nothing.
    #[test]
    fn a_call_that_does_not_read_after_a_read_that_failed_loses_the_connection() {
        after_a_read_that_failed(counted_call(), false, false);
    }

    /// Such a write on a connection the broker has closed sends its count on the process's.
    #[test]
    fn a_call_after_a_read_that_failed_on_a_closed_connection_sends_its_count_on_the_process() {
        after_a_read_that_failed(counted_call(), false, true);
    }

    /// `BC_INCREFS` of 3, then a `BC_TRANSACTION` of nothing.
    fn counted_call() -> Vec<u8> {
        let mut call = increfs(3);
        call.extend_from_slice(&binder::BC_TRANSACTION.to_ne_bytes());
        call.extend_from_slice(&TransactionData::default().to_bytes());
        call
    }

    /// A read that fails after a command, counts, then `last`, the connection `closed` or not.
    fn after_a_read_that_failed(last: Vec<u8>, reads: bool, closed: bool) {
        let (ours, broker) = UnixStream::pair().unwrap();
        broker
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let (ask, answered) = caller(process(ours));
        let answer = || answered.recv_timeout(Duration::from_secs(10)).unwrap();
        let mut control = Inbox::new();
        // Told before the read, so that the command and the frame it cannot take come together.
        ask.send((increfs(1), false)).unwrap();
        let first = accept(&mut control, &broker);
        assert_eq!(answer(), (Ok(()), Vec::new(), 0));
        let mut frames = Vec::new();
        let node = Node { ptr: 7, cookie: 8 };
        FromBroker::IncRefs(node).encode(&mut frames).unwrap();
        FromBroker::ThreadOk.encode(&mut frames).unwrap();
        send(&first, &frames, &[], true).unwrap();
        ask.send((Vec::new(), true)).unwrap();
        let (did, read, lost) = answer();
        assert_eq!(
            (did, lost),
            (Ok(()), 0),
            "the read is good for what it was given"
        );
        let mut given = binder::BR_NOOP.to_ne_bytes().to_vec();
        with_node(binder::BR_INCREFS, node, &mut given);
        assert_eq!(read, given);
        // Counts go on the connection; `last` loses it.
        ask.send((increfs(2), false)).unwrap();
        assert_eq!(answer(), (Ok(()), Vec::new(), 0));
        let mut inbox = Inbox::new();
        let mut written = Vec::new();
        while written.len() < 3 {
            written.push(next_frame(&mut inbox, &first).0);
        }
        let commands = [
            ToBroker::IncRefs(1),
            ToBroker::Wait { consumed: 1 },
            ToBroker::IncRefs(2),
        ];
        assert_eq!(written, commands.map(frame_to));
        let incref = frame_to(ToBroker::IncRefs(3));
        if closed {
            hang_up(first);
            ask.send((last, reads)).unwrap();
            assert_eq!(answer(), (Err(Errno::PIPE), Vec::new(), 1));
            assert_eq!(next_frame(&mut control, &broker).0, incref);
            return;
        }
        ask.send((last, reads)).unwrap();
        assert_eq!(answer(), (Err(Errno::PIPE), Vec::new(), 1));
        // Of `last`, its count alone, behind what went before: no `Wait`, no call.
        assert_eq!(next_frame(&mut inbox, &first).0, incref);
        assert!(matches!(inbox.frame(), Ok(None)));
        assert!(matches!(inbox.fill(&first, true), Err(StreamError::Closed)));
    }

    /// A connection closed to writes takes the write whole, nothing is sent again; the read fails.
    #[test]
    fn a_connection_closed_to_writes_takes_the_write_and_the_read_after_fails() {
        let (ours, broker) = UnixStream::pair().unwrap();
        broker
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let (ask, answered) = caller(process(ours));
        let answer = || answered.recv_timeout(Duration::from_secs(10)).unwrap();
        let mut control = Inbox::new();
        ask.send((increfs(1), false)).unwrap();
        let first = accept(&mut control, &broker);
        assert_eq!(answer(), (Ok(()), Vec::new(), 0));
        first.shutdown(std::net::Shutdown::Write).unwrap();
        ask.send((counted_call(), true)).unwrap();
        assert_eq!(answer(), (Err(Errno::PIPE), Vec::new(), 1));
        // All of it on the thread's connection, the call too: the broker reads it to its end.
        let mut inbox = Inbox::new();
        assert_eq!(
            next_frame(&mut inbox, &first).0,
            frame_to(ToBroker::IncRefs(1))
        );
        assert_eq!(
            next_frame(&mut inbox, &first).0,
            frame_to(ToBroker::IncRefs(3))
        );
        let (call, _) = next_frame(&mut inbox, &first);
        let (head, body) = call.split_at(rsbinder_broker::wire::HEADER_LEN);
        let header = rsbinder_broker::wire::Header::decode(head.try_into().unwrap()).unwrap();
        let call = ToBroker::decode(header, body).unwrap();
        assert!(matches!(call, ToBroker::Transaction(_)), "{call:?}");
        assert!(matches!(inbox.fill(&first, true), Err(StreamError::Closed)));
        assert!(matches!(control.frame(), Ok(None)));
        assert!(
            !control.fill(&broker, false).unwrap(),
            "nothing on the process's"
        );
    }

    /// A walk of the commands finds a transaction behind others, and none in a buffer cut short.
    #[test]
    fn a_transaction_among_commands_is_found() {
        let mut write = increfs(1);
        assert!(!has_transaction(&write));
        write.extend_from_slice(&binder::BC_TRANSACTION.to_ne_bytes());
        assert!(has_transaction(&write));
        assert!(!has_transaction(&binder::BC_INCREFS.to_ne_bytes()));
    }

    thread_local! {
        /// The broker [`active`] gives on this thread: its calls and its dropped links go there.
        pub(super) static HOME: Cell<Option<&'static BrokerProcess>> = const { Cell::new(None) };
    }

    /// Sends a oneway call of `buffer` with one descriptor on `theirs`; the descriptor's far end.
    fn deliver(theirs: &UnixStream, buffer: u64) -> UnixStream {
        let (far, sent) = UnixStream::pair().unwrap();
        let mut data = binder::BINDER_TYPE_FD.to_le_bytes().to_vec();
        data.resize(OBJECT_SIZE, 0);
        let offsets = 0u64.to_le_bytes();
        let call = Incoming {
            buffer,
            target: Node { ptr: 0, cookie: 0 },
            code: 1,
            flags: binder::TF_ONE_WAY,
            sender_pid: 0,
            sender_euid: 0,
            data: &data,
            offsets: Offsets::from_le_bytes(&offsets).unwrap(),
            fd_count: 1,
        };
        let mut frame = Vec::new();
        FromBroker::Transaction(call).encode(&mut frame).unwrap();
        let mut gone = send(theirs, &frame, &[sent.as_fd()], true).unwrap();
        while gone < frame.len() {
            gone += send(theirs, &frame[gone..], &[], true).unwrap();
        }
        far.set_nonblocking(true).unwrap();
        far
    }

    /// A delivery no read took goes back when its link drops; one a read took is its reader's.
    #[test]
    fn a_delivery_no_read_took_goes_back_with_its_link_and_one_read_stays() {
        use std::io::Read;
        let (ours, broker) = UnixStream::pair().unwrap();
        let process: &'static BrokerProcess = Box::leak(Box::new(process(ours)));
        HOME.with(|home| home.set(Some(process)));
        let link = |mine| Link {
            channel: Channel::new(mine),
            taken: 1,
            pending: Vec::new(),
            unread: None,
            cleared: Vec::new(),
            owed: 0,
            broken: false,
            failed: None,
        };
        // Whether the descriptor a delivery carried is open anywhere: its far end has no EOF.
        let open = |mut far: &UnixStream| match far.read(&mut [0u8; 1]) {
            Ok(0) => false,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => true,
            other => panic!("{other:?}"),
        };
        let lent = || process.lent.lock().unwrap().len();
        let mut control = Inbox::new();

        // Room for `BR_NOOP` alone: the delivery's command waits in the link, which is dropped.
        let (mine, theirs) = UnixStream::pair().unwrap();
        let mut left = link(mine);
        let far = deliver(&theirs, 7);
        assert_eq!(received(process, &mut left, &mut [0u8; 8]), Ok(4));
        assert!(left.unread.is_some() && open(&far));
        assert_eq!(lent(), 1);
        drop(left);
        assert!(!open(&far), "its descriptor is closed");
        assert_eq!(lent(), 0, "its memory is let go");
        broker
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let freed = next_frame(&mut control, &broker).0;
        assert_eq!(
            freed,
            frame_to(ToBroker::FreeBuffer(7)),
            "the broker is told"
        );

        // Room for the command: the read has it, and the link's drop takes nothing back.
        let (mine, theirs) = UnixStream::pair().unwrap();
        let mut read_from = link(mine);
        let far = deliver(&theirs, 8);
        let mut read = [0u8; 256];
        let size = std::mem::size_of::<binder::binder_transaction_data>();
        assert_eq!(received(process, &mut read_from, &mut read), Ok(8 + size));
        assert_eq!(word_at(&read, 4), Some(binder::BR_TRANSACTION));
        assert!(read_from.unread.is_none());
        drop(read_from);
        assert!(open(&far), "its descriptor is the reader's");
        assert_eq!(lent(), 1, "its memory waits for `BC_FREE_BUFFER`");
        broker.set_nonblocking(true).unwrap();
        assert!(!control.fill(&broker, false).unwrap(), "nothing is sent");
        HOME.with(|home| home.set(None));
    }

    /// A clear-done no read took is left to the process when its link drops; one read is not.
    #[test]
    #[cfg(target_os = "linux")]
    #[serial_test::serial(binder)]
    fn a_clear_done_no_read_took_is_owed_when_its_link_drops() {
        use crate::ProcessState;
        use std::io::Write;
        ProcessState::init_default().expect("init_default");
        const HANDLE: u32 = 0x7fff_ff09;
        let (ours, _broker) = UnixStream::pair().unwrap();
        let process = process(ours);
        let (mine, mut theirs) = UnixStream::pair().unwrap();
        let mut link = Link {
            channel: Channel::new(mine),
            taken: 1,
            pending: Vec::new(),
            unread: None,
            cleared: Vec::new(),
            owed: 0,
            broken: false,
            failed: None,
        };
        let mut frame = Vec::new();
        let done = FromBroker::ClearDeathNotificationDone {
            cookie: HANDLE.into(),
        };
        done.encode(&mut frame).unwrap();
        ProcessState::finish_owed_death_clears();

        // Read whole: the command is its reader's, and the link's drop lists nothing.
        theirs.write_all(&frame).unwrap();
        assert_eq!(received(&process, &mut link, &mut [0u8; 16]), Ok(16));
        assert_eq!(link.cleared, [0u64; 0]);
        // Room for `BR_NOOP` alone: the command waits in the link, which is dropped.
        theirs.write_all(&frame).unwrap();
        assert_eq!(received(&process, &mut link, &mut [0u8; 8]), Ok(4));
        assert_eq!(link.cleared, [u64::from(HANDLE)]);
        ProcessState::note_death_clear(HANDLE);
        drop(link);
        let owed = ProcessState::death_clears_in_flight(HANDLE);
        ProcessState::finish_owed_death_clears();
        let cleared = ProcessState::death_clears_in_flight(HANDLE);
        assert_eq!((owed, cleared), (1, 0), "the clear's done is recorded");
    }

    /// A flush that loses its link under the death lock leaves the link's clear-done for after it.
    #[test]
    #[cfg(target_os = "linux")]
    #[serial_test::serial(binder)]
    fn a_flush_under_the_death_lock_that_loses_its_connection_leaves_its_clear_done_owed() {
        use crate::ProcessState;
        ProcessState::init_default().expect("init_default");
        const CLEARED: u32 = 0x7fff_ff0a;
        const LINKED: u32 = 0x7fff_ff0b;
        let (ours, _broker) = UnixStream::pair().unwrap();
        let process: &'static BrokerProcess = Box::leak(Box::new(process(ours)));
        let (done, ended) = mpsc::channel();
        // A thread of its own: one that took the death lock again would never end.
        std::thread::spawn(move || {
            HOME.with(|home| home.set(Some(process)));
            let (mine, theirs) = UnixStream::pair().unwrap();
            let cookie = u64::from(CLEARED);
            let mut pending = Vec::new();
            with_word(
                binder::BR_CLEAR_DEATH_NOTIFICATION_DONE,
                cookie,
                &mut pending,
            );
            let link = Link {
                channel: Channel::new(mine),
                taken: 1,
                pending,
                unread: None,
                cleared: vec![cookie],
                owed: 0,
                broken: false,
                failed: None,
            };
            LINK.with(|slot| *slot.borrow_mut() = Some(link));
            ProcessState::finish_owed_death_clears();
            ProcessState::note_death_clear(CLEARED);
            // The broker's end is gone: the request's write fails, and the link drops in the lock.
            hang_up(theirs);
            let linked = ProcessState::as_self().link_death(LINKED, 1);
            let owed = ProcessState::death_clears_in_flight(CLEARED);
            ProcessState::finish_owed_death_clears();
            let cleared = ProcessState::death_clears_in_flight(CLEARED);
            let _ = done.send((linked, connections_lost(), owed, cleared));
            HOME.with(|home| home.set(None));
        });
        let ended = ended.recv_timeout(Duration::from_secs(10));
        let (linked, lost, owed, cleared) =
            ended.expect("the link's drop ran a clear-done in the lock");
        // The write is counted as consumed, as the module says: the request is taken as sent.
        assert_eq!(linked, Ok(()));
        assert_eq!(lost, 1, "the connection was lost in the flush");
        assert_eq!(
            (owed, cleared),
            (1, 0),
            "the clear-done runs after the lock"
        );
    }

    /// A big-endian host is refused a broker: a frame's objects are little-endian (module doc).
    #[test]
    #[cfg(target_endian = "big")]
    fn a_big_endian_host_is_refused_a_broker() {
        let (ours, _broker) = UnixStream::pair().unwrap();
        let refused = adopt(ours, 0, 4096).err().and_then(|e| e.raw_os_error());
        assert_eq!(refused, Some(Errno::NOSYS.raw_os_error()));
        assert!(active().is_none(), "nothing was set up");
    }

    /// A delivery's memory is read at the address it gave after its lending was moved (Miri).
    #[test]
    fn a_delivered_parcel_is_read_at_its_address_after_more_are_lent() {
        let lent = Mutex::new(HashMap::new());
        let data: Vec<u8> = (0..24).collect();
        let parcel = Incoming {
            buffer: 5,
            target: Node { ptr: 0, cookie: 0 },
            code: 1,
            flags: 0,
            sender_pid: 0,
            sender_euid: 0,
            data: &data,
            offsets: Offsets::EMPTY,
            fd_count: 0,
        };
        let mut out = Vec::new();
        delivery(binder::BR_TRANSACTION, parcel, Vec::new(), &lent, &mut out);
        // More lendings grow the map, which moves the first.
        for buffer in 6..70 {
            let more = Incoming { buffer, ..parcel };
            delivery(binder::BR_REPLY, more, Vec::new(), &lent, &mut Vec::new());
        }
        let address = TransactionData::from_bytes(&bytes_at(&out, 4)).buffer as usize;
        // SAFETY: lent and not yet freed: `lent` holds it for the read.
        let read = unsafe { std::slice::from_raw_parts(address as *const u8, data.len()) };
        assert_eq!(read, &data[..]);
    }
}
