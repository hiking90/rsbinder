// Copyright 2026 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Frames on a Unix stream socket, with the file descriptors that go with
//! them.
//!
//! A frame's descriptors are sent as `SCM_RIGHTS` with its first byte: the
//! sender puts the bytes before that frame in one `sendmsg` and starts
//! another at the frame ([`send`] is one such call). The receiver need not
//! read frame by frame. Descriptors reach it no later than the first byte
//! they were sent with and in the order they were sent, so [`Inbox`] keeps
//! them in a queue and gives each frame as many as its header counts, from
//! the front. A header that counts more than have arrived is a broken
//! stream, and so are descriptors left over once every byte read has been
//! taken as frames.

use std::collections::VecDeque;
use std::io::{self, IoSlice, IoSliceMut};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use rustix::io::Errno;
use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags};
use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags};

use crate::wire::{Header, WireError, HEADER_LEN, MAX_FDS};

/// Room for the descriptors of two frames: one `recvmsg` can end inside the next frame.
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
    /// the system dropped some for want of room or of descriptor numbers (Linux's
    /// `MSG_CTRUNC`, FreeBSD's `EMFILE`/`ENFILE` from the read).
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

/// A frame as [`Inbox::frame`] gives it: its header, its body, and its
/// file descriptors.
pub type Frame<'a> = (Header, &'a [u8], Vec<OwnedFd>);

/// What has been read from a connection and not yet taken as frames.
#[derive(Default)]
pub struct Inbox {
    /// Room to read into, written once when it grows: what was read is `at..end` of it.
    bytes: Vec<u8>,
    /// Where the bytes not yet taken start.
    at: usize,
    /// Where the bytes read end.
    end: usize,
    descriptors: VecDeque<OwnedFd>,
}

impl Inbox {
    /// Nothing read.
    pub fn new() -> Self {
        Self::default()
    }

    /// Reads once from `socket`. With `wait` false a socket with nothing to read gives
    /// `Ok(false)`; `Ok(true)` is bytes read.
    ///
    /// # Errors
    ///
    /// [`StreamError::Closed`] at the end of the stream, [`StreamError::Descriptors`] when the
    /// system dropped descriptors, and the socket's own failures.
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
                other => break other,
            }
        };
        let read = match read {
            Ok(read) => read,
            Err(error) => {
                if error == Errno::AGAIN || error == Errno::WOULDBLOCK {
                    return Ok(false);
                }
                // FreeBSD's `MSG_CTRUNC`: the read fails, the bytes stay, the descriptors go.
                if error == Errno::MFILE || error == Errno::NFILE {
                    return Err(StreamError::Descriptors);
                }
                return Err(StreamError::Io(error.into()));
            }
        };
        self.end = filled + read.bytes;
        for message in control.drain() {
            if let RecvAncillaryMessage::ScmRights(descriptors) = message {
                for descriptor in descriptors {
                    #[cfg(target_vendor = "apple")]
                    rustix::io::fcntl_setfd(&descriptor, rustix::io::FdFlags::CLOEXEC)
                        .map_err(io::Error::from)?;
                    self.descriptors.push_back(descriptor);
                }
            }
        }
        if read.flags.contains(ReturnFlags::CTRUNC) {
            return Err(StreamError::Descriptors);
        }
        if read.bytes == 0 {
            return Err(StreamError::Closed);
        }
        Ok(true)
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

    /// The next whole frame read, with its descriptors, or `None` when more bytes are needed.
    ///
    /// The body borrows the inbox: it is taken, and gone from the inbox, when the borrow ends.
    ///
    /// # Errors
    ///
    /// [`StreamError::Wire`] and [`StreamError::Descriptors`]; the connection is to be closed.
    pub fn frame(&mut self) -> Result<Option<Frame<'_>>, StreamError> {
        let unread = &self.bytes[self.at..self.end];
        let Some(header) = unread.first_chunk::<HEADER_LEN>() else {
            // Descriptors with no byte of a frame behind them belong to nothing.
            if unread.is_empty() && !self.descriptors.is_empty() {
                return Err(StreamError::Descriptors);
            }
            return Ok(None);
        };
        let header = Header::decode(*header).map_err(StreamError::Wire)?;
        let count = usize::from(header.fd_count);
        if self.descriptors.len() < count {
            return Err(StreamError::Descriptors);
        }
        let end = HEADER_LEN + header.body_len as usize;
        if unread.len() < end {
            return Ok(None);
        }
        let descriptors = self.descriptors.drain(..count).collect();
        let body = &self.bytes[self.at + HEADER_LEN..self.at + end];
        self.at += end;
        Ok(Some((header, body, descriptors)))
    }
}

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
        let call = Outgoing {
            handle: 0,
            code,
            flags: 0,
            data: b"body",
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
        let mut seen = Vec::new();
        while seen.len() < 2 {
            assert!(inbox.fill(&far, false).expect("read"));
            while let Some((header, body, descriptors)) = inbox.frame().expect("frames") {
                seen.push((code_of(header, body), descriptors.len()));
            }
        }
        assert_eq!(seen, [(1, 0), (2, 2)]);
        // A piece of the third, read with its descriptor, is not a frame yet.
        while inbox.fill(&far, false).expect("read") {}
        assert!(inbox.frame().expect("frames").is_none());
        send(&near, tail, &[], true).expect("sent");
        assert!(inbox.fill(&far, false).expect("read"));
        let (header, body, descriptors) = inbox.frame().expect("frames").expect("the third");
        assert_eq!((code_of(header, body), descriptors.len()), (3, 1));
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
