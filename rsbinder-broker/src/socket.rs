// Copyright 2026 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Frames on a Unix stream socket, with the file descriptors that go with
//! them.
//!
//! A frame's descriptors are sent as `SCM_RIGHTS` with its first byte: the
//! sender puts the bytes before that frame in one `sendmsg` and starts
//! another at the frame ([`send`] is one such call). The receiver need not
//! read frame by frame. Descriptors reach it no later than the first byte
//! they were sent with and in the order they were sent, and one `recvmsg`
//! brings those of one `sendmsg` at most (Linux stops after the data they
//! came with, FreeBSD before them). So [`Inbox`] keeps what each read
//! brought as one record, and gives each frame that counts descriptors the
//! record at the front. A header that counts descriptors when no record has
//! arrived is a broken stream, and so is a record of another count, or one
//! left over once every byte read has been taken as frames, or one more than
//! the frame whose bytes are still being read can take: an inbox that waits
//! for the rest of a frame keeps the descriptors of one read at most, which
//! are as many as two frames may count (`FD_SPACE`).
//!
//! A read whose descriptors the system had no numbers for (Linux sets
//! `MSG_CTRUNC` and installs what fits; FreeBSD fails the read with
//! `EMFILE` and leaves the bytes) makes a lost record. The frame that takes
//! it comes out as [`Frame::Lost`]: its bytes, which are all there, and no
//! descriptors. The stream reads on past it, so that the one delivery fails
//! and not the connection, as on the driver (`binder_apply_fd_fixups`).
//! On Apple systems, whose reads are not known to keep to one `sendmsg`'s
//! descriptors, records are not kept apart and such a read fails as
//! [`StreamError::Descriptors`].
//!
//! [`send`] puts one byte in the `sendmsg` that carries descriptors, so that
//! one that fails sent nothing: FreeBSD and XNU report a write that failed
//! after part of it went as a failure and no more. A sender the system
//! refuses the descriptors of (a number that is not open, `ETOOMANYREFS`,
//! no memory for them) marks the frame with [`strip`] and sends it without
//! them. The mark is the top bit of the header's `fd_count`; the frame comes
//! out as [`Frame::Lost`] whatever was read with it, and fails alone at the
//! receiver as one the receiver lost the descriptors of.

use std::collections::VecDeque;
use std::io::{self, IoSlice, IoSliceMut};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use rustix::io::Errno;
use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags};
use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags};

use crate::wire::{Header, WireError, HEADER_LEN, MAX_FDS};

/// Room for two frames' descriptors: Linux and FreeBSD read one frame's at most, Apple unknown.
const FD_SPACE: usize = rustix::cmsg_space!(ScmRights(2 * MAX_FDS));

/// How many bytes one `recvmsg` asks for.
const CHUNK: usize = 64 * 1024;

/// Why what was read is not a stream of frames.
#[derive(Debug)]
pub enum StreamError {
    /// The socket failed.
    Io(io::Error),
    /// The peer closed its end.
    Closed,
    /// A header that is no header.
    Wire(WireError),
    /// A frame counts descriptors that did not come, descriptors came that no frame counts, or
    /// more came than the frame that takes them counts. On Apple systems also: the system dropped
    /// some for want of descriptor numbers (`EMFILE`, `ENFILE`, `MSG_CTRUNC`).
    Descriptors,
}

impl std::fmt::Display for StreamError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StreamError::Io(error) => write!(f, "{error}"),
            StreamError::Closed => write!(f, "the peer closed the connection"),
            StreamError::Wire(error) => write!(f, "{error}"),
            StreamError::Descriptors => {
                write!(f, "file descriptors that do not match the frames")
            }
        }
    }
}

impl std::error::Error for StreamError {}

impl From<io::Error> for StreamError {
    fn from(error: io::Error) -> Self {
        StreamError::Io(error)
    }
}

/// A frame as [`Inbox::frame`] gives it.
#[derive(Debug)]
pub enum Frame<'a> {
    /// Its header, its body, and its file descriptors.
    Whole(Header, &'a [u8], Vec<OwnedFd>),
    /// A frame whose descriptors the system dropped where it was read, or whose sender left them
    /// out ([`strip`]): its header and its body, which are whole, and whether it was its sender
    /// that left them out. Those of its descriptors that were installed are closed.
    Lost(Header, &'a [u8], bool),
}

/// The descriptors one read brought.
#[derive(Debug)]
struct Record {
    descriptors: Vec<OwnedFd>,
    /// The system dropped some or all of them: the frame that takes the record is lost.
    lost: bool,
    /// Where its frame starts in the stream, known after a read that failed (FreeBSD's `EMFILE`).
    starts: Option<u64>,
}

/// What has been read from a connection and not yet taken as frames.
#[derive(Default)]
pub struct Inbox {
    /// Room to read into, written once when it grows: what was read is `at..end` of it.
    bytes: Vec<u8>,
    /// Where the bytes not yet taken start.
    at: usize,
    /// Where the bytes read end.
    end: usize,
    /// The bytes taken as frames so far: the stream's position of `at`.
    taken: u64,
    records: VecDeque<Record>,
}

impl Inbox {
    /// Nothing read.
    pub fn new() -> Self {
        Self::default()
    }

    /// Reads once from `socket`. With `wait` false a socket with nothing to read gives
    /// `Ok(false)`; `Ok(true)` is bytes read. A read the system failed for want of descriptor
    /// numbers is a lost record, and the bytes it left are read at once.
    ///
    /// # Errors
    ///
    /// [`StreamError::Closed`] at the end of the stream, the socket's own failures, and on Apple
    /// systems [`StreamError::Descriptors`] when the system dropped descriptors.
    pub fn fill(&mut self, socket: impl AsFd, wait: bool) -> Result<bool, StreamError> {
        // What was taken goes once it is at least half of what is held: each byte moves once.
        if self.at >= self.end - self.at {
            self.bytes.copy_within(self.at..self.end, 0);
            self.end -= self.at;
            self.at = 0;
        }
        let filled = self.end;
        // Zeroed when the room grows, not at each read: a read then costs what it reads.
        if self.bytes.len() < filled + CHUNK {
            self.bytes.resize(filled + CHUNK, 0);
        }
        let mut space = [MaybeUninit::uninit(); FD_SPACE];
        let mut control = RecvAncillaryBuffer::new(&mut space);
        let flags = if wait {
            RECV_FLAGS
        } else {
            RECV_FLAGS | RecvFlags::DONTWAIT
        };
        let read = loop {
            let mut into = [IoSliceMut::new(&mut self.bytes[filled..])];
            match rustix::net::recvmsg(&socket, &mut into, &mut control, flags) {
                Err(Errno::INTR) => {}
                // FreeBSD's `MSG_CTRUNC`: the descriptors go, their bytes stay for the next read.
                Err(Errno::MFILE | Errno::NFILE) if KEEPS_RECORDS => {
                    let next = self.taken + (filled - self.at) as u64;
                    self.lose(Vec::new(), Some(next));
                }
                other => break other,
            }
        };
        let read = match read {
            Ok(read) => read,
            Err(error) => {
                if error == Errno::AGAIN || error == Errno::WOULDBLOCK {
                    return Ok(false);
                }
                if error == Errno::MFILE || error == Errno::NFILE {
                    return Err(StreamError::Descriptors);
                }
                return Err(StreamError::Io(error.into()));
            }
        };
        self.end = filled + read.bytes;
        let mut descriptors = Vec::new();
        for message in control.drain() {
            if let RecvAncillaryMessage::ScmRights(received) = message {
                for descriptor in received {
                    #[cfg(target_vendor = "apple")]
                    rustix::io::fcntl_setfd(&descriptor, rustix::io::FdFlags::CLOEXEC)
                        .map_err(io::Error::from)?;
                    descriptors.push(descriptor);
                }
            }
        }
        // Linux installs what fits and drops the rest.
        let lost = read.flags.contains(ReturnFlags::CTRUNC);
        if lost && !KEEPS_RECORDS {
            return Err(StreamError::Descriptors);
        }
        if lost {
            self.lose(descriptors, None);
        } else if !descriptors.is_empty() {
            let (lost, starts) = (false, None);
            self.records.push_back(Record {
                descriptors,
                lost,
                starts,
            });
        }
        if read.bytes == 0 {
            return Err(StreamError::Closed);
        }
        Ok(true)
    }

    fn lose(&mut self, installed: Vec<OwnedFd>, starts: Option<u64>) {
        self.records.push_back(Record {
            descriptors: installed,
            lost: true,
            starts,
        });
    }

    /// As a read whose descriptors the system dropped, ahead of the bytes read next: a lost
    /// record with `installed`, those of them the system installed. `at_next_byte` is FreeBSD's
    /// case, where the frame that takes the record starts at the next byte read. For tests of
    /// what is done with a lost frame: a process has no other way to lose descriptors than to
    /// run out of numbers, which a test cannot do to its process alone.
    #[doc(hidden)]
    pub fn __lose_descriptors(&mut self, installed: Vec<OwnedFd>, at_next_byte: bool) {
        let next = self.taken + (self.end - self.at) as u64;
        self.lose(installed, at_next_byte.then_some(next));
    }

    /// Whether the bytes of a whole frame have been read: [`frame`](Self::frame) would not ask
    /// for more.
    pub fn ready(&self) -> bool {
        let unread = &self.bytes[self.at..self.end];
        let header = unread.first_chunk::<HEADER_LEN>();
        // A header that is none counts: `frame` has an answer for it, an error.
        header.is_some_and(|header| match marked(*header) {
            Ok((header, _)) => unread.len() >= HEADER_LEN + header.body_len as usize,
            Err(_) => true,
        })
    }

    /// The next whole frame read, with its descriptors or as lost, or `None` when more bytes are
    /// needed.
    ///
    /// The body borrows the inbox: it is taken, and gone from the inbox, when the borrow ends.
    ///
    /// # Errors
    ///
    /// [`StreamError::Wire`] and [`StreamError::Descriptors`]; the connection is to be closed.
    pub fn frame(&mut self) -> Result<Option<Frame<'_>>, StreamError> {
        let unread = &self.bytes[self.at..self.end];
        let Some(header) = unread.first_chunk::<HEADER_LEN>() else {
            // Descriptors no byte follows are no frame's; a read that failed is before its bytes.
            let next = Some(self.taken);
            let mut records = self.records.iter();
            let orphans = records.any(|record| !record.lost || record.starts != next);
            // The bytes of a header are one frame's: one record at most.
            if (unread.is_empty() && orphans) || self.records.len() > 1 {
                return Err(StreamError::Descriptors);
            }
            return Ok(None);
        };
        let (header, stripped) = marked(*header).map_err(StreamError::Wire)?;
        let count = usize::from(header.fd_count);
        // The mark is for descriptors left out: a frame that counts none has none to leave.
        if stripped && count == 0 {
            return Err(StreamError::Descriptors);
        }
        // Descriptors come no later than the first byte they were sent with.
        if count > 0 && !stripped && !self.have_for(count) {
            return Err(StreamError::Descriptors);
        }
        let end = HEADER_LEN + header.body_len as usize;
        if unread.len() < end {
            // All that is read is this frame's: a record that is not its own is no frame's.
            if self.records.len() > usize::from(count > 0 && !stripped) {
                return Err(StreamError::Descriptors);
            }
            return Ok(None);
        }
        let descriptors = match count {
            0 => Some(Vec::new()),
            _ if stripped => None,
            _ => self.take(count)?,
        };
        let body = &self.bytes[self.at + HEADER_LEN..self.at + end];
        self.at += end;
        self.taken += end as u64;
        Ok(Some(match descriptors {
            Some(descriptors) => Frame::Whole(header, body, descriptors),
            None => Frame::Lost(header, body, stripped),
        }))
    }

    /// Whether the descriptors of a frame that counts `count` have come, whole or lost.
    fn have_for(&self, count: usize) -> bool {
        if KEEPS_RECORDS {
            return !self.records.is_empty();
        }
        let have = self.records.iter().map(|record| record.descriptors.len());
        have.sum::<usize>() >= count
    }

    /// The descriptors of the frame at `taken` that counts `count`; `None` for a lost frame.
    fn take(&mut self, count: usize) -> Result<Option<Vec<OwnedFd>>, StreamError> {
        if !KEEPS_RECORDS {
            let mut taken = Vec::with_capacity(count);
            while taken.len() < count {
                let Some(record) = self.records.front_mut() else {
                    return Err(StreamError::Descriptors);
                };
                let wanted = (count - taken.len()).min(record.descriptors.len());
                taken.extend(record.descriptors.drain(..wanted));
                if record.descriptors.is_empty() {
                    self.records.pop_front();
                }
            }
            return Ok(Some(taken));
        }
        let record = self.records.pop_front().ok_or(StreamError::Descriptors)?;
        let have = record.descriptors.len();
        match record.lost {
            false if have == count => Ok(Some(record.descriptors)),
            // Another frame where the failed read was: it dropped bytes too, and the stream broke.
            true if have < count && record.starts.is_none_or(|at| at == self.taken) => Ok(None),
            // More than the frame counts, whether some were dropped or not.
            _ => Err(StreamError::Descriptors),
        }
    }
}

/// Whether each read's descriptors are a record of their own; see the module.
const KEEPS_RECORDS: bool = !cfg!(target_vendor = "apple");

#[cfg(not(target_vendor = "apple"))]
const RECV_FLAGS: RecvFlags = RecvFlags::CMSG_CLOEXEC;
#[cfg(target_vendor = "apple")]
const RECV_FLAGS: RecvFlags = RecvFlags::empty();

#[cfg(not(target_vendor = "apple"))]
const SEND_FLAGS: SendFlags = SendFlags::NOSIGNAL;
#[cfg(target_vendor = "apple")]
const SEND_FLAGS: SendFlags = SendFlags::empty();

/// The bit of a header's last byte that says the frame's descriptors were left out.
const STRIPPED: u8 = 0x80;

/// The header in `bytes`, and whether its frame was sent without the descriptors it counts.
fn marked(mut bytes: [u8; HEADER_LEN]) -> Result<(Header, bool), WireError> {
    let stripped = bytes[HEADER_LEN - 1] & STRIPPED != 0;
    bytes[HEADER_LEN - 1] &= !STRIPPED;
    Ok((Header::decode(bytes)?, stripped))
}

/// Marks the frame at the front of `frames` as sent without its descriptors: what a sender does
/// when a [`send`] with them failed, before it sends the frame again with none.
pub fn strip(frames: &mut [u8]) {
    if let Some(last) = frames.get_mut(HEADER_LEN - 1) {
        *last |= STRIPPED;
    }
}

/// Whether `error` is the peer's end: its process or thread ended, or it closed the connection.
pub fn peer_gone(error: &io::Error) -> bool {
    use io::ErrorKind::{BrokenPipe, ConnectionReset, NotConnected};
    matches!(error.kind(), BrokenPipe | ConnectionReset | NotConnected)
}

/// One `sendmsg` of `bytes`; with `descriptors`, of the first byte and them. Returns how many
/// bytes went; `Ok(0)` for a socket with no room when `wait` is false.
///
/// # Errors
///
/// The socket's failures, and more descriptors than one message holds. One with `descriptors`
/// sent nothing: the stream is where it was, unless [`peer_gone`].
pub fn send(
    socket: impl AsFd,
    bytes: &[u8],
    descriptors: &[BorrowedFd<'_>],
    wait: bool,
) -> io::Result<usize> {
    // One byte goes or none does: no failure hides bytes that went.
    let bytes = match descriptors {
        [] => bytes,
        _ => &bytes[..bytes.len().min(1)],
    };
    let mut space = [MaybeUninit::uninit(); FD_SPACE];
    let mut control = SendAncillaryBuffer::new(&mut space);
    let attached = descriptors.is_empty()
        || (!bytes.is_empty() && control.push(SendAncillaryMessage::ScmRights(descriptors)));
    if !attached {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let flags = if wait {
        SEND_FLAGS
    } else {
        SEND_FLAGS | SendFlags::DONTWAIT
    };
    loop {
        match rustix::net::sendmsg(&socket, &[IoSlice::new(bytes)], &mut control, flags) {
            Ok(sent) => return Ok(sent),
            Err(Errno::INTR) => {}
            Err(error) if !wait && (error == Errno::AGAIN || error == Errno::WOULDBLOCK) => {
                return Ok(0);
            }
            Err(error) => return Err(error.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{Offsets, Outgoing, ToBroker};
    use std::os::unix::net::UnixStream;

    /// [`super::send`], and the bytes after the one that went with the descriptors.
    fn send(
        socket: &UnixStream,
        bytes: &[u8],
        descriptors: &[BorrowedFd<'_>],
        wait: bool,
    ) -> io::Result<usize> {
        let sent = super::send(socket, bytes, descriptors, wait)?;
        if descriptors.is_empty() || sent == 0 || sent == bytes.len() {
            return Ok(sent);
        }
        Ok(sent + super::send(socket, &bytes[sent..], &[], wait)?)
    }

    fn frame(code: u32, fds: u16) -> Vec<u8> {
        frame_of(code, fds, b"body")
    }

    fn frame_of(code: u32, fds: u16, data: &[u8]) -> Vec<u8> {
        let call = Outgoing {
            handle: 0,
            code,
            flags: 0,
            data,
            offsets: Offsets::EMPTY,
            fd_count: fds,
        };
        let mut bytes = Vec::new();
        ToBroker::Transaction(call)
            .encode(&mut bytes)
            .expect("a frame");
        bytes
    }

    fn code_of(header: Header, body: &[u8]) -> u32 {
        match ToBroker::decode(header, body).expect("a frame") {
            ToBroker::Transaction(call) => call.code,
            other => panic!("{other:?}"),
        }
    }

    /// What a frame came out as: its code, and its descriptors' count or `None` for lost.
    fn seen(frame: Frame<'_>) -> (u32, Option<usize>) {
        match frame {
            Frame::Whole(header, body, descriptors) => {
                (code_of(header, body), Some(descriptors.len()))
            }
            Frame::Lost(header, body, _) => (code_of(header, body), None),
        }
    }

    /// Every frame the bytes read so far hold, as [`seen`] gives them.
    fn taken(inbox: &mut Inbox) -> Vec<(u32, Option<usize>)> {
        let mut all = Vec::new();
        while let Some(frame) = inbox.frame().expect("frames") {
            all.push(seen(frame));
        }
        all
    }

    /// Reads all that has been sent, and the frames it holds.
    #[cfg(not(target_vendor = "apple"))]
    fn read_all(inbox: &mut Inbox, socket: &UnixStream) -> Vec<(u32, Option<usize>)> {
        let mut all = Vec::new();
        while inbox.fill(socket, false).expect("read") {
            all.extend(taken(inbox));
        }
        all
    }

    /// Frames read in whatever pieces the socket gives come out whole, each with its descriptors.
    #[test]
    fn frames_come_out_whole_with_their_own_descriptors() {
        let (near, far) = UnixStream::pair().expect("a pair");
        let (file, other) = UnixStream::pair().expect("descriptors to send");
        // Three frames in three sends: the middle one has two descriptors, the last one one.
        let frames = [frame(1, 0), frame(2, 2), frame(3, 1)];
        assert_eq!(
            send(&near, &frames[0], &[], true).expect("sent"),
            frames[0].len()
        );
        let two = [file.as_fd(), other.as_fd()];
        assert_eq!(
            send(&near, &frames[1], &two, true).expect("sent"),
            frames[1].len()
        );
        // The last one in two pieces: its descriptor goes with the first.
        let (head, tail) = frames[2].split_at(5);
        assert_eq!(send(&near, head, &[file.as_fd()], true).expect("sent"), 5);

        let mut inbox = Inbox::new();
        let mut got = Vec::new();
        while got.len() < 2 {
            assert!(inbox.fill(&far, false).expect("read"));
            got.extend(taken(&mut inbox));
        }
        assert_eq!(got, [(1, Some(0)), (2, Some(2))]);
        // A piece of the third, read with its descriptor, is not a frame yet.
        while inbox.fill(&far, false).expect("read") {}
        assert!(inbox.frame().expect("frames").is_none());
        send(&near, tail, &[], true).expect("sent");
        assert!(inbox.fill(&far, false).expect("read"));
        let third = inbox.frame().expect("frames").expect("the third");
        assert_eq!(seen(third), (3, Some(1)));
        assert!(inbox.frame().expect("frames").is_none());

        drop(near);
        assert!(matches!(inbox.fill(&far, true), Err(StreamError::Closed)));
    }

    #[test]
    fn descriptors_that_match_no_frame_break_the_stream() {
        // A header that counts a descriptor that was not sent.
        let (near, far) = UnixStream::pair().expect("a pair");
        send(&near, &frame(1, 1), &[], true).expect("sent");
        let mut inbox = Inbox::new();
        inbox.fill(&far, false).expect("read");
        assert!(matches!(inbox.frame(), Err(StreamError::Descriptors)));

        // A descriptor sent with a frame that counts none.
        let (near, far) = UnixStream::pair().expect("a pair");
        send(&near, &frame(1, 0), &[near.as_fd()], true).expect("sent");
        let mut inbox = Inbox::new();
        while inbox.fill(&far, false).expect("read") {}
        assert!(inbox.frame().expect("the frame itself").is_some());
        assert!(matches!(inbox.frame(), Err(StreamError::Descriptors)));

        // Bytes that are no header.
        let (near, far) = UnixStream::pair().expect("a pair");
        send(&near, &[0xff; 16], &[], true).expect("sent");
        let mut inbox = Inbox::new();
        inbox.fill(&far, false).expect("read");
        assert!(matches!(inbox.frame(), Err(StreamError::Wire(_))));
    }

    /// A frame takes one record whole: one that holds another count breaks the stream.
    #[test]
    #[cfg(not(target_vendor = "apple"))]
    fn a_frame_takes_one_record_of_its_own_count() {
        let (near, far) = UnixStream::pair().expect("a pair");
        send(&near, &frame(1, 1), &[near.as_fd(), near.as_fd()], true).expect("sent");
        let mut inbox = Inbox::new();
        while inbox.fill(&far, false).expect("read") {}
        assert!(matches!(inbox.frame(), Err(StreamError::Descriptors)));
    }

    /// A frame sent marked, without the descriptors it counts, is lost and the stream reads on.
    #[test]
    fn a_frame_marked_as_sent_without_its_descriptors_comes_out_lost() {
        let (near, far) = UnixStream::pair().expect("a pair");
        let mut frames = [frame(1, 2), frame(3, 0)].concat();
        strip(&mut frames);
        send(&near, &frames, &[], true).expect("sent");
        let mut inbox = Inbox::new();
        inbox.fill(&far, false).expect("read");
        assert_eq!(taken(&mut inbox), [(1, None), (3, Some(0))]);

        let (near, far) = UnixStream::pair().expect("a pair");
        let mut frames = [frame(1, 2), frame(2, 1)].concat();
        strip(&mut frames);
        send(&near, &frames, &[], true).expect("sent");
        let mut inbox = Inbox::new();
        inbox.fill(&far, false).expect("read");
        let first = inbox.frame().unwrap().unwrap();
        assert!(matches!(first, Frame::Lost(_, _, true)), "by its sender");
        assert_eq!(seen(first), (1, None));
        // The frame behind it counts one that did not come either, and says nothing of it.
        assert!(matches!(inbox.frame(), Err(StreamError::Descriptors)));
    }

    /// A send with descriptors is of one byte, so that one that fails sent nothing.
    #[test]
    fn a_send_with_descriptors_is_of_one_byte() {
        let (near, far) = UnixStream::pair().expect("a pair");
        let bytes = frame(1, 1);
        let sent = super::send(&near, &bytes, &[near.as_fd()], true).expect("sent");
        assert_eq!(sent, 1);
        let mut inbox = Inbox::new();
        while inbox.fill(&far, false).expect("read") {}
        assert_eq!((inbox.end - inbox.at, inbox.records.len()), (1, 1));
    }

    /// FreeBSD's `EMFILE`: the frame at the next byte is lost, and the stream reads on past it.
    #[test]
    #[cfg(not(target_vendor = "apple"))]
    fn a_frame_whose_descriptors_were_dropped_comes_out_lost() {
        let (near, far) = UnixStream::pair().expect("a pair");
        let mut inbox = Inbox::new();
        inbox.__lose_descriptors(Vec::new(), true);
        // The record before any byte of its frame belongs to that frame, not to nothing.
        assert!(inbox.frame().expect("nothing yet").is_none());
        send(&near, &frame(1, 1), &[], true).expect("sent");
        inbox.fill(&far, false).expect("read");
        let first = inbox.frame().unwrap().unwrap();
        assert!(matches!(first, Frame::Lost(_, _, false)), "by this read");
        assert_eq!(seen(first), (1, None));
        send(&near, &frame(2, 0), &[], true).expect("sent");
        send(&near, &frame(3, 1), &[near.as_fd()], true).expect("sent");
        let got = read_all(&mut inbox, &far);
        assert_eq!(got, [(2, Some(0)), (3, Some(1))]);
    }

    /// Linux's `MSG_CTRUNC`: what was installed goes with the lost frame, closed.
    #[test]
    #[cfg(not(target_vendor = "apple"))]
    fn the_descriptors_installed_for_a_lost_frame_are_closed() {
        use std::io::Write;
        let (near, far) = UnixStream::pair().expect("a pair");
        let (installed, mut other) = UnixStream::pair().expect("a descriptor to lose");
        let mut inbox = Inbox::new();
        inbox.__lose_descriptors(vec![OwnedFd::from(installed)], false);
        send(&near, &frame(1, 2), &[], true).expect("sent");
        assert_eq!(read_all(&mut inbox, &far), [(1, None)]);
        let written = other.write(b"x").map_err(|error| error.kind());
        assert_eq!(
            written,
            Err(io::ErrorKind::BrokenPipe),
            "the installed one was closed"
        );
    }

    /// A lost record holds fewer than its frame counts: as many or more is a broken stream.
    #[test]
    #[cfg(not(target_vendor = "apple"))]
    fn a_lost_record_with_all_its_frame_counts_breaks_the_stream() {
        let (near, far) = UnixStream::pair().expect("a pair");
        let mut inbox = Inbox::new();
        let kept = near.as_fd().try_clone_to_owned().expect("a descriptor");
        inbox.__lose_descriptors(vec![kept], false);
        send(&near, &frame(1, 1), &[], true).expect("sent");
        inbox.fill(&far, false).expect("read");
        assert!(matches!(inbox.frame(), Err(StreamError::Descriptors)));
    }

    /// A lost frame read in two pieces, the next one's record between them: each takes its own.
    #[test]
    #[cfg(not(target_vendor = "apple"))]
    fn a_lost_frame_read_in_pieces_does_not_take_the_next_frames_descriptors() {
        let (near, far) = UnixStream::pair().expect("a pair");
        let first = frame_of(1, 1, &[7; 1000]);
        let (head, tail) = first.split_at(100);
        let mut inbox = Inbox::new();
        inbox.__lose_descriptors(Vec::new(), true);
        send(&near, head, &[], true).expect("sent");
        assert_eq!(read_all(&mut inbox, &far), []);
        send(&near, tail, &[], true).expect("sent");
        send(&near, &frame(2, 1), &[near.as_fd()], true).expect("sent");
        assert_eq!(read_all(&mut inbox, &far), [(1, None), (2, Some(1))]);
    }

    /// A record for the frame at one byte that a frame at another takes breaks the stream.
    #[test]
    #[cfg(not(target_vendor = "apple"))]
    fn a_lost_record_for_another_place_in_the_stream_breaks_it() {
        let (near, far) = UnixStream::pair().expect("a pair");
        let mut inbox = Inbox::new();
        inbox.__lose_descriptors(Vec::new(), true);
        send(&near, &frame(1, 0), &[], true).expect("sent");
        send(&near, &frame(2, 1), &[], true).expect("sent");
        inbox.fill(&far, false).expect("read");
        assert_eq!(
            seen(inbox.frame().expect("a frame").expect("one")),
            (1, Some(0))
        );
        assert!(matches!(inbox.frame(), Err(StreamError::Descriptors)));
    }

    /// Descriptors that came with a frame that counts none are not kept: the stream is broken.
    #[test]
    #[cfg(not(target_vendor = "apple"))]
    fn descriptors_no_frame_takes_break_the_stream_and_are_not_kept() {
        // Sent with the pieces of one frame, of its body or of its header: it counts one at most.
        for (counted, pieces, size) in [(0, 1, 100), (1, 2, 100), (1, 2, 3)] {
            let (near, far) = UnixStream::pair().expect("a pair");
            let whole = frame_of(1, counted, &[7; 1000]);
            let mut inbox = Inbox::new();
            for piece in whole.chunks(size).take(pieces) {
                assert!(inbox.frame().expect("the pieces so far").is_none());
                send(&near, piece, &[near.as_fd()], true).expect("sent");
                while inbox.fill(&far, false).expect("read") {}
            }
            assert!(matches!(inbox.frame(), Err(StreamError::Descriptors)));
            assert_eq!(inbox.records.len(), pieces);
        }

        // Installed in part (`MSG_CTRUNC`) for a frame that counts none, and its bytes all taken.
        let (near, far) = UnixStream::pair().expect("a pair");
        let mut inbox = Inbox::new();
        let installed = near.as_fd().try_clone_to_owned().expect("a descriptor");
        inbox.__lose_descriptors(vec![installed], false);
        send(&near, &frame(1, 0), &[], true).expect("sent");
        inbox.fill(&far, false).expect("read");
        assert_eq!(
            seen(inbox.frame().expect("a frame").expect("one")),
            (1, Some(0))
        );
        assert!(matches!(inbox.frame(), Err(StreamError::Descriptors)));

        // A read that failed (FreeBSD's `EMFILE`) where a frame that counts none then started.
        let (near, far) = UnixStream::pair().expect("a pair");
        let mut inbox = Inbox::new();
        inbox.__lose_descriptors(Vec::new(), true);
        send(&near, &frame(1, 0), &[], true).expect("sent");
        inbox.fill(&far, false).expect("read");
        assert_eq!(
            seen(inbox.frame().expect("a frame").expect("one")),
            (1, Some(0))
        );
        assert!(matches!(inbox.frame(), Err(StreamError::Descriptors)));
    }

    #[test]
    fn a_full_socket_takes_nothing_when_not_waited_for() {
        let (near, _far) = UnixStream::pair().expect("a pair");
        let block = vec![0u8; 1 << 16];
        let mut sent = 0;
        loop {
            match send(&near, &block, &[], false).expect("no failure") {
                0 => break,
                some => sent += some,
            }
        }
        assert!(sent > 0);
        assert!(send(&near, &[1], &[near.as_fd(), near.as_fd()], false).is_ok());
        assert!(
            send(&near, &[], &[near.as_fd()], true).is_err(),
            "nothing to carry them"
        );
    }
}
