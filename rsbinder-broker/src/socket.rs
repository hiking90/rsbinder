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
//! left over once every byte read has been taken as frames.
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
    /// A frame whose descriptors the system dropped: its header and its body, which are whole.
    /// Those of its descriptors that were installed are closed.
    Lost(Header, &'a [u8]),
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
        header.is_some_and(|header| match Header::decode(*header) {
            Ok(header) => unread.len() >= HEADER_LEN + header.body_len as usize,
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
            // Descriptors no byte follows are no frame's; a lost record comes before its bytes.
            let orphans = self.records.iter().any(|record| !record.lost);
            if unread.is_empty() && orphans {
                return Err(StreamError::Descriptors);
            }
            return Ok(None);
        };
        let header = Header::decode(*header).map_err(StreamError::Wire)?;
        let count = usize::from(header.fd_count);
        // Descriptors come no later than the first byte they were sent with.
        if count > 0 && !self.have_for(count) {
            return Err(StreamError::Descriptors);
        }
        let end = HEADER_LEN + header.body_len as usize;
        if unread.len() < end {
            return Ok(None);
        }
        let descriptors = match count {
            0 => Some(Vec::new()),
            _ => self.take(count)?,
        };
        let body = &self.bytes[self.at + HEADER_LEN..self.at + end];
        self.at += end;
        self.taken += end as u64;
        Ok(Some(match descriptors {
            Some(descriptors) => Frame::Whole(header, body, descriptors),
            None => Frame::Lost(header, body),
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

/// One `sendmsg` of `bytes`, with `descriptors` on it. Returns how many bytes went, the
/// descriptors with the first of them; `Ok(0)` for a socket with no room when `wait` is false.
///
/// # Errors
///
/// The socket's failures, and more descriptors than one message holds.
pub fn send(
    socket: impl AsFd,
    bytes: &[u8],
    descriptors: &[BorrowedFd<'_>],
    wait: bool,
) -> io::Result<usize> {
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
            Frame::Lost(header, body) => (code_of(header, body), None),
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
        inbox.fill(&far, false).expect("read");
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
        inbox.fill(&far, false).expect("read");
        assert!(matches!(inbox.frame(), Err(StreamError::Descriptors)));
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
        send(&near, &frame(2, 0), &[], true).expect("sent");
        send(&near, &frame(3, 1), &[near.as_fd()], true).expect("sent");
        let got = read_all(&mut inbox, &far);
        assert_eq!(got, [(1, None), (2, Some(0)), (3, Some(1))]);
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
