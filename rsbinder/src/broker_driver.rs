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
//!   the driver does. One read ends with the first transaction, reply or
//!   death notification, as the driver's does.
//! * The `BR_TRANSACTION_COMPLETE` of a `BC_REPLY` without objects is made
//!   here when the reply is sent; the broker sends no frame for it. The
//!   driver's says the reply was queued, and what is done with it here is
//!   the same whether it was or not (a reply's failure is logged, not
//!   returned), so the thread does not wait for the broker to say it. A
//!   reply the broker refuses, as it does from a thread that is handling no
//!   call, is the one case that differs: its `BR_FAILED_REPLY` comes at a
//!   later read. A reply with objects asks the broker for its completion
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
//!   process's connection. Dropping it is `BINDER_THREAD_EXIT`.
//! * The ioctls that have a frame (`BINDER_SET_MAX_THREADS`,
//!   `BINDER_SET_CONTEXT_MGR_EXT`, `BINDER_GET_NODE_INFO_FOR_REF`) are sent
//!   and answered on the process's connection. Those the broker has nothing
//!   for (freezing, extended errors, the oneway spam report) fail with
//!   `ENOTTY`, as on a driver too old to know them.
//!
//! A transaction too large for a frame is refused here with
//! `BR_FAILED_REPLY`, where the driver would refuse it for want of room in
//! its target. A reply too large costs the thread its connection, which the
//! broker reports to the caller as `BR_DEAD_REPLY`: there is no frame that
//! says a reply failed.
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
//! read fails with `EMFILE`: the thread's next call makes a new one, a
//! looper leaves the pool.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, IntoRawFd, OwnedFd};
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use rsbinder_broker::socket::{send, Frame, Inbox, StreamError};
use rsbinder_broker::wire::{FromBroker, Incoming, Node, Offsets, Outgoing, ToBroker};
use rsbinder_broker::wire::{NOTHING_TO_RETURN, REPLY_WANTS_COMPLETE, VERSION};
use rustix::io::Errno;

use crate::sys::binder;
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
        if bytes.is_empty() {
            return Ok(());
        }
        let mut sent = send(&self.stream, bytes, descriptors, true)?;
        while sent < bytes.len() {
            sent += send(&self.stream, &bytes[sent..], &[], true)?;
        }
        Ok(())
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
    _words: Box<[u64]>,
}

/// A thread's own connection.
struct Link {
    channel: Channel,
    /// The frames taken from it so far: what `Wait` reports.
    taken: u64,
    /// `BR_*` bytes made here and not yet given to a read.
    pending: Vec<u8>,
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
}

thread_local! {
    static LINK: RefCell<Option<Link>> = const { RefCell::new(None) };
}

/// The process's side of a broker: its connection, and the memory lent to delivered parcels.
pub(crate) struct BrokerProcess {
    control: Mutex<Channel>,
    lent: Mutex<HashMap<usize, Lent>>,
}

static ACTIVE: OnceLock<BrokerProcess> = OnceLock::new();

/// The broker this process is on, if it is on one.
pub(crate) fn active() -> Option<&'static BrokerProcess> {
    ACTIVE.get()
}

/// Whether `path` is a socket: a broker's, where a device node is the driver's.
pub(crate) fn is_socket(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| meta.file_type().is_socket())
}

fn broken(error: StreamError) -> io::Error {
    match error {
        StreamError::Io(error) => error,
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

    /// `BINDER_THREAD_EXIT`: the thread's connection closes, which is how the broker knows.
    pub(crate) fn thread_exit(&self) {
        let _ = LINK.try_with(|link| link.borrow_mut().take());
    }

    /// A thread's connection: one end of a pair, the other handed to the broker.
    fn link(&self) -> Result<Link, Errno> {
        let (mine, theirs) = UnixStream::pair().map_err(errno)?;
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
        })
    }

    /// `BINDER_WRITE_READ`: the commands of `write` to the broker, and, if `read` has room, the
    /// commands the broker has for this thread into it, waiting for the first.
    ///
    /// # Safety
    ///
    /// As [`binder::write_read`]: a `BC_TRANSACTION` or `BC_REPLY` in `write` names memory that
    /// is readable for the sizes it gives, and file descriptors that are open.
    pub(crate) unsafe fn write_read(
        &self,
        write: &[u8],
        read: &mut [u8],
        bwr: &mut binder::binder_write_read,
    ) -> Result<(), Errno> {
        let done = LINK.try_with(|slot| {
            let mut slot = slot.borrow_mut();
            let link = match &mut *slot {
                Some(link) => link,
                empty => empty.insert(self.link()?),
            };
            let mut consumed = write.len();
            let reads = !read.is_empty();
            // SAFETY: the caller's contract.
            let sent = unsafe { self.send_commands(Some(&mut *link), write, reads, &mut consumed) };
            bwr.write_consumed = consumed as _;
            if let Err(error) = sent {
                // A reply that could not be sent: the caller is told by the connection's end.
                if error == Errno::MSGSIZE {
                    let pending = std::mem::take(&mut link.pending);
                    *slot = None;
                    let mut fresh = self.link()?;
                    fresh.pending = pending;
                    *slot = Some(fresh);
                    return Ok(());
                }
                return Err(error);
            }
            if !read.is_empty() {
                let received = self.receive(link, read);
                // A stream that cannot be read on past a frame: the broker sees the thread end.
                if received.is_err() {
                    *slot = None;
                }
                bwr.read_consumed = received? as _;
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
        let sent = self.write_batch(link.as_deref(), &mut batch);
        done.and(sent)
    }

    /// Writes `batch` in one `sendmsg`, on the process's connection without a `link`; empties it.
    fn write_batch(&self, link: Option<&Link>, batch: &mut Batch<'_>) -> Result<(), Errno> {
        let (frames, with) = (&batch.frames, &batch.descriptors);
        let written = match link {
            Some(link) => link.channel.write(frames, with),
            None if frames.is_empty() => Ok(()),
            None => self.control().write(frames, with),
        };
        batch.frames.clear();
        batch.descriptors.clear();
        written.map_err(errno)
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
            let frame = match command {
                binder::BC_TRANSACTION | binder::BC_REPLY => {
                    let reply = command == binder::BC_REPLY;
                    if link.is_none() {
                        return Err(Errno::INVAL);
                    }
                    let mut frame = Vec::new();
                    // SAFETY: the caller's contract.
                    match unsafe { transaction(argument, reply, &mut frame) } {
                        Ok((descriptors, completes, waits)) => {
                            batch.called |= waits;
                            // Descriptors go with the first byte of a write: this frame starts one.
                            if !descriptors.is_empty() {
                                self.write_batch(link.as_deref(), batch)?;
                                batch.descriptors = descriptors;
                            }
                            batch.frames.extend_from_slice(&frame);
                            // A reply without objects: the broker sends nothing for it.
                            if let (true, Some(link)) = (completes, &mut *link) {
                                let complete = binder::BR_TRANSACTION_COMPLETE.to_ne_bytes();
                                link.pending.extend_from_slice(&complete);
                            }
                            continue;
                        }
                        Err(Errno::MSGSIZE) => {
                            let refused = binder::BR_FAILED_REPLY.to_ne_bytes();
                            if let Some(link) = link {
                                link.pending.extend_from_slice(&refused);
                            }
                            if reply {
                                return Err(Errno::MSGSIZE);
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
                binder::BC_ENTER_LOOPER => ToBroker::EnterLooper,
                binder::BC_REGISTER_LOOPER => ToBroker::RegisterLooper,
                binder::BC_EXIT_LOOPER => ToBroker::ExitLooper,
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
            frame.encode(&mut batch.frames).map_err(|_| Errno::INVAL)?;
        }
        Ok(())
    }

    /// Fills `read`: `BR_NOOP`, then each frame's command up to one that ends a read or will not fit.
    fn receive(&self, link: &mut Link, read: &mut [u8]) -> Result<usize, Errno> {
        let noop = binder::BR_NOOP.to_ne_bytes();
        let Some(head) = read.first_chunk_mut::<4>() else {
            return Ok(0);
        };
        *head = noop;
        let mut filled = noop.len();
        loop {
            if link.pending.is_empty() {
                let waits = filled == noop.len();
                let lent = &self.lent;
                let pending = &mut link.pending;
                let taken = link.channel.take_if(waits, |delivered| match delivered {
                    Delivered::Whole(frame, descriptors) => {
                        Taken::Command(command(frame, descriptors, lent, pending))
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
                    None => return Ok(filled),
                };
                if ends {
                    // The read ends with this command, once it is in.
                    let fits = link.pending.len() <= read.len() - filled;
                    if fits {
                        read[filled..filled + link.pending.len()].copy_from_slice(&link.pending);
                        filled += link.pending.len();
                        link.pending.clear();
                    }
                    return Ok(filled);
                }
            }
            if link.pending.len() > read.len() - filled {
                return Ok(filled);
            }
            read[filled..filled + link.pending.len()].copy_from_slice(&link.pending);
            filled += link.pending.len();
            link.pending.clear();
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
                Some(Frame::Lost(header, body)) => {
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
        let status = i32::from(StatusCode::FailedTransaction).to_ne_bytes();
        let failed = Outgoing {
            handle: 0,
            code: 0,
            flags: binder::TF_STATUS_CODE,
            data: &status,
            offsets: Offsets::EMPTY,
            fd_count: 0,
        };
        let failed = ToBroker::Reply(failed);
        failed.encode(&mut frames).map_err(|_| Errno::INVAL)?;
    }
    Ok(frames)
}

/// Appends to `out` the `BR_*` command `frame` stands for. `Ok(true)` if a read ends with it.
fn command(
    frame: FromBroker<'_>,
    descriptors: Vec<OwnedFd>,
    lent: &Mutex<HashMap<usize, Lent>>,
    out: &mut Vec<u8>,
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
            delivery(binder::BR_TRANSACTION, parcel, descriptors, lent, out);
            return Ok(true);
        }
        FromBroker::Reply(parcel) => {
            delivery(binder::BR_REPLY, parcel, descriptors, lent, out);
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

/// A delivered parcel into memory of its own, and the `BR_TRANSACTION` or `BR_REPLY` naming it.
fn delivery(
    command: u32,
    parcel: Incoming<'_>,
    descriptors: Vec<OwnedFd>,
    lent: &Mutex<HashMap<usize, Lent>>,
    out: &mut Vec<u8>,
) {
    let offsets = parcel.offsets.as_le_bytes();
    let offsets_at = parcel.data.len().next_multiple_of(8);
    // In words, aligned as the driver's buffer; never empty, so each has an address to free by.
    let mut words = vec![0u64; ((offsets_at + offsets.len()) / 8).max(1)].into_boxed_slice();
    let address = words.as_mut_ptr() as usize;
    {
        // SAFETY: the box is `8 * len` initialised bytes, and no other reference to it exists.
        let bytes = unsafe { std::slice::from_raw_parts_mut(address as *mut u8, words.len() * 8) };
        bytes[..parcel.data.len()].copy_from_slice(parcel.data);
        // Each descriptor object gets the number its descriptor has here: the parcel owns it.
        let objects = descriptor_objects(parcel.data, parcel.offsets);
        for (at, descriptor) in objects.into_iter().zip(descriptors) {
            let number = descriptor.into_raw_fd() as u32;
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
    let data = binder::binder_transaction_data {
        target: binder::binder_transaction_data__bindgen_ty_1 {
            ptr: parcel.target.ptr,
        },
        cookie: parcel.target.cookie,
        code: parcel.code,
        flags: parcel.flags,
        sender_pid: parcel.sender_pid,
        sender_euid: parcel.sender_euid,
        data_size: parcel.data.len() as _,
        offsets_size: offsets.len() as _,
        data: binder::binder_transaction_data__bindgen_ty_2 {
            ptr: binder::binder_transaction_data__bindgen_ty_2__bindgen_ty_1 {
                buffer: address as _,
                offsets: (address + offsets_at) as _,
            },
        },
    };
    out.extend_from_slice(&command.to_ne_bytes());
    let size = std::mem::size_of::<binder::binder_transaction_data>();
    // SAFETY: a `repr(C)` struct of integers with no padding, read as its bytes.
    out.extend_from_slice(unsafe {
        std::slice::from_raw_parts((&raw const data).cast::<u8>(), size)
    });
}

/// Appends a described transaction's frame to `out`; its descriptors, or `EMSGSIZE` and no frame.
///
/// # Safety
///
/// The data and the offsets it names are readable for their sizes, and the file descriptors in
/// its `BINDER_TYPE_FD` objects are open, for as long as `'a`.
unsafe fn transaction<'a>(
    argument: &[u8],
    reply: bool,
    out: &mut Vec<u8>,
) -> Result<(Vec<BorrowedFd<'a>>, bool, bool), Errno> {
    let size = std::mem::size_of::<binder::binder_transaction_data>();
    if argument.len() < size {
        return Err(Errno::INVAL);
    }
    // SAFETY: `argument` holds `size` bytes, and every bit pattern is a value of the struct.
    let described: binder::binder_transaction_data =
        unsafe { std::ptr::read_unaligned(argument.as_ptr().cast()) };
    // SAFETY: both arms of each union are plain integers of the size read.
    let (handle, addresses) = unsafe { (described.target.handle, described.data.ptr) };
    let slice = |address: u64, len: u64| -> &[u8] {
        if len == 0 {
            return &[];
        }
        // SAFETY: the caller's contract: readable for `len` bytes while this call lasts.
        unsafe { std::slice::from_raw_parts(address as usize as *const u8, len as usize) }
    };
    let data = slice(addresses.buffer, described.data_size);
    // The offsets are host words in memory and little-endian in the frame.
    let listed = slice(addresses.offsets, described.offsets_size);
    let listed: Vec<u8> = listed
        .chunks_exact(8)
        .flat_map(|word| u64::from_ne_bytes(*word.first_chunk().unwrap_or(&[0; 8])).to_le_bytes())
        .collect();
    let offsets = Offsets::from_le_bytes(&listed).ok_or(Errno::INVAL)?;
    let descriptors: Vec<BorrowedFd<'a>> = descriptor_objects(data, offsets)
        .into_iter()
        .filter_map(|at| word_at(data, at + 8))
        // SAFETY: the caller's contract: open for as long as `'a`.
        .map(|number| unsafe { BorrowedFd::borrow_raw(number as i32) })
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
        fd_count: u16::try_from(descriptors.len()).map_err(|_| Errno::MSGSIZE)?,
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

    /// The broker takes a thread's `AddThread` and drops its socket unattached, keeping the
    /// process's connection open: the thread's wait for `ThreadOk` ends at once with an error.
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
}
