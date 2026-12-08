// Copyright 2026 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The frames a process and the broker exchange over a Unix stream socket.
//!
//! A frame is an 8-byte [`Header`] and a body of [`Header::body_len`] bytes.
//! Every integer is little-endian, whatever the host.
//!
//! ```text
//! offset  size  field
//!      0     4  body_len   bytes after the header
//!      4     2  op         which frame this is
//!      6     2  fd_count   file descriptors sent with the frame's first byte
//! ```
//!
//! On a socket the top bit of `fd_count` says the descriptors were left out
//! (`socket::strip`); [`Header::decode`] refuses a header that has it.
//!
//! The frames follow the binder driver's `BC_*` and `BR_*` commands one for
//! one where the driver has a command, so that the code above the driver in
//! rsbinder writes and reads the same commands on either. They differ from
//! the driver's structures where a socket forces it:
//!
//! * A transaction carries its bytes. The driver's `binder_transaction_data`
//!   holds two addresses in the caller's memory, which mean nothing across a
//!   socket: the frame has the data and the object offsets in its body.
//! * A received transaction names its buffer by a number the broker gives,
//!   [`Incoming::buffer`], and the process returns that number in
//!   [`ToBroker::FreeBuffer`]. The driver uses the buffer's address.
//! * A file descriptor travels as `SCM_RIGHTS` with the frame. The `n`-th
//!   `BINDER_TYPE_FD` object of the data, in offset order, is the `n`-th
//!   descriptor; the number in the object's handle field is the sender's
//!   and means nothing to the receiver until its library writes the
//!   descriptor it received there.
//! * A thread says when it starts to read, and how many frames of its
//!   connection it has read by then: [`ToBroker::Wait`]. The driver knows a
//!   thread waits, and with nothing left to take, because the thread is
//!   inside its `ioctl`.
//!
//! The data of a transaction is a `Parcel` in the kernel layout: 24-byte
//! `flat_binder_object`s at the listed offsets, their fields little-endian.
//!
//! A process has one connection, which starts with [`ToBroker::Hello`], and
//! one more for each thread that talks to the broker. A thread's connection
//! is one end of a `socketpair` whose other end the process sends over its
//! own connection with [`ToBroker::AddThread`]; the broker answers on the
//! new connection with [`FromBroker::ThreadOk`]. Closing a thread's
//! connection is the driver's `BINDER_THREAD_EXIT`, and closing the
//! process's is the process's death.
//!
//! This module decodes the shape of a frame and nothing more: that a handle
//! exists, that the offsets point at objects inside the data, and that
//! `fd_count` matches the data's `BINDER_TYPE_FD` objects are the broker's
//! checks.

use std::fmt;

/// The version [`ToBroker::Hello`] and [`FromBroker::HelloOk`] carry.
///
/// A release that changes any frame raises it. The broker refuses a
/// `Hello` of another version, so a process and its broker come from one
/// release.
pub const VERSION: u32 = 1;

/// In the `flags` of a [`ToBroker::Reply`]: the sender waits for
/// [`FromBroker::TransactionComplete`], behind what it is told of the objects
/// in the reply. The broker takes the bit off before it passes the flags on.
///
/// A reply that carries objects sets it. What the sender is told of an
/// object it sent (`BR_INCREFS`, `BR_ACQUIRE`) has to reach it while it still
/// holds the reply, and the completion is what tells it they have all come.
/// A reply without objects is told nothing, and its sender makes the
/// `BR_TRANSACTION_COMPLETE` itself. The bit is one the driver's `TF_*`
/// flags do not use.
pub const REPLY_WANTS_COMPLETE: u32 = 1 << 31;

/// In [`Incoming::buffer`]: the broker holds nothing for this delivery, and
/// no [`ToBroker::FreeBuffer`] is to be sent for it.
///
/// A reply without objects has it. What the driver frees when a buffer is
/// returned is the room it takes in the receiver's mapping and the counts on
/// the objects in it. Here the bytes are in the receiver's own memory once
/// delivered, so a reply with no objects leaves the broker nothing to keep,
/// and its receiver need not write to say it is done. Such a reply takes
/// room of its receiver's limit only as it is delivered: one too large for
/// the room left fails, and once delivered it counts for nothing. A call
/// always has a number: its buffer holds the object it is for, and the next
/// oneway call for that object waits on its return.
pub const NOTHING_TO_RETURN: u64 = 0;

/// The size of a [`Header`].
pub const HEADER_LEN: usize = 8;

/// The largest receive limit a process is given: the size the binder driver
/// clamps a receive mapping to (`SZ_4M`, `drivers/android/binder_alloc.c`).
pub const MAX_RECEIVE_LIMIT: u32 = 4 * 1024 * 1024;

/// The largest body: a transaction that fills [`MAX_RECEIVE_LIMIT`], and the
/// fixed part in front of it.
pub const MAX_BODY: usize = MAX_RECEIVE_LIMIT as usize + INCOMING_FIXED;

/// The most file descriptors one frame carries, as a frame of rsbinder's RPC
/// Unix transport: well under what one `SCM_RIGHTS` message holds.
pub const MAX_FDS: usize = 64;

const OUTGOING_FIXED: usize = 24;
const INCOMING_FIXED: usize = 48;

mod op {
    pub const HELLO: u16 = 0x01;
    pub const SET_MAX_THREADS: u16 = 0x02;
    pub const ADD_THREAD: u16 = 0x03;
    pub const SET_CONTEXT_MANAGER: u16 = 0x04;
    pub const NODE_INFO_FOR_REF: u16 = 0x05;
    pub const STATE: u16 = 0x06;
    pub const ENTER_LOOPER: u16 = 0x10;
    pub const REGISTER_LOOPER: u16 = 0x11;
    pub const EXIT_LOOPER: u16 = 0x12;
    pub const WAIT: u16 = 0x13;
    pub const TRANSACTION: u16 = 0x14;
    pub const REPLY: u16 = 0x15;
    pub const FREE_BUFFER: u16 = 0x16;
    pub const INCREFS: u16 = 0x17;
    pub const ACQUIRE: u16 = 0x18;
    pub const RELEASE: u16 = 0x19;
    pub const DECREFS: u16 = 0x1a;
    pub const INCREFS_DONE: u16 = 0x1b;
    pub const ACQUIRE_DONE: u16 = 0x1c;
    pub const REQUEST_DEATH_NOTIFICATION: u16 = 0x1d;
    pub const CLEAR_DEATH_NOTIFICATION: u16 = 0x1e;
    pub const DEAD_BINDER_DONE: u16 = 0x1f;

    pub const HELLO_OK: u16 = 0x81;
    pub const THREAD_OK: u16 = 0x82;
    pub const STATUS: u16 = 0x83;
    pub const NODE_INFO: u16 = 0x84;
    pub const STATE_TEXT: u16 = 0x85;
    pub const TRANSACTION_COMPLETE: u16 = 0x90;
    pub const DEAD_REPLY: u16 = 0x91;
    pub const FAILED_REPLY: u16 = 0x92;
    pub const ERROR: u16 = 0x93;
    pub const SPAWN_LOOPER: u16 = 0x94;
    pub const INCOMING_TRANSACTION: u16 = 0x95;
    pub const INCOMING_REPLY: u16 = 0x96;
    pub const NODE_INCREFS: u16 = 0x97;
    pub const NODE_ACQUIRE: u16 = 0x98;
    pub const NODE_RELEASE: u16 = 0x99;
    pub const NODE_DECREFS: u16 = 0x9a;
    pub const DEAD_BINDER: u16 = 0x9b;
    pub const CLEAR_DEATH_NOTIFICATION_DONE: u16 = 0x9c;
}

/// Why bytes are not a frame, or a frame cannot be written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireError {
    /// A body of this many bytes is over [`MAX_BODY`].
    BodyTooLarge(usize),
    /// This many file descriptors is over [`MAX_FDS`], or not the number
    /// this op carries.
    BadFdCount {
        /// The frame's op.
        op: u16,
        /// The count it has.
        fd_count: usize,
    },
    /// No frame in this direction has this op.
    UnknownOp(u16),
    /// The body is not the length this op's fields add up to.
    BadLength {
        /// The frame's op.
        op: u16,
    },
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            WireError::BodyTooLarge(len) => {
                write!(f, "a frame body of {len} bytes is over {MAX_BODY}")
            }
            WireError::BadFdCount { op, fd_count } => {
                write!(
                    f,
                    "frame {op:#04x} cannot carry {fd_count} file descriptors"
                )
            }
            WireError::UnknownOp(op) => write!(f, "no frame has op {op:#04x}"),
            WireError::BadLength { op } => {
                write!(f, "the body of frame {op:#04x} has the wrong length")
            }
        }
    }
}

impl std::error::Error for WireError {}

/// The 8 bytes in front of every frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    /// The bytes that follow the header.
    pub body_len: u32,
    /// Which frame this is; [`ToBroker::decode`] or [`FromBroker::decode`]
    /// reads it.
    pub op: u16,
    /// The file descriptors that arrive with the frame's first byte.
    pub fd_count: u16,
}

impl Header {
    /// Reads a header, refusing a body over [`MAX_BODY`] and a descriptor
    /// count over [`MAX_FDS`] before anything is allocated for either.
    ///
    /// # Errors
    ///
    /// [`WireError::BodyTooLarge`] and [`WireError::BadFdCount`].
    pub fn decode(bytes: [u8; HEADER_LEN]) -> Result<Self, WireError> {
        let [l0, l1, l2, l3, o0, o1, f0, f1] = bytes;
        let header = Header {
            body_len: u32::from_le_bytes([l0, l1, l2, l3]),
            op: u16::from_le_bytes([o0, o1]),
            fd_count: u16::from_le_bytes([f0, f1]),
        };
        if header.body_len as usize > MAX_BODY {
            return Err(WireError::BodyTooLarge(header.body_len as usize));
        }
        if usize::from(header.fd_count) > MAX_FDS {
            return Err(WireError::BadFdCount {
                op: header.op,
                fd_count: usize::from(header.fd_count),
            });
        }
        Ok(header)
    }

    /// The header's bytes.
    pub fn encode(self) -> [u8; HEADER_LEN] {
        let [l0, l1, l2, l3] = self.body_len.to_le_bytes();
        let [o0, o1] = self.op.to_le_bytes();
        let [f0, f1] = self.fd_count.to_le_bytes();
        [l0, l1, l2, l3, o0, o1, f0, f1]
    }
}

/// A local object as its owner names it: the two values the owner put in
/// the `flat_binder_object` that first carried it. The broker keeps them
/// and gives them back; it never reads them as addresses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Node {
    /// `flat_binder_object.binder`.
    pub ptr: u64,
    /// `flat_binder_object.cookie`.
    pub cookie: u64,
}

/// The object offsets of a transaction: 8 little-endian bytes each, the
/// position of one `flat_binder_object` in the data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Offsets<'a>(&'a [u8]);

impl<'a> Offsets<'a> {
    /// No offsets: a transaction without objects.
    pub const EMPTY: Offsets<'static> = Offsets(&[]);

    /// `bytes` as offsets, or `None` when its length is not a multiple of 8.
    pub fn from_le_bytes(bytes: &'a [u8]) -> Option<Self> {
        (bytes.len() % 8 == 0).then_some(Offsets(bytes))
    }

    /// The bytes as they are in the frame.
    pub fn as_le_bytes(self) -> &'a [u8] {
        self.0
    }

    /// How many offsets there are.
    pub fn len(self) -> usize {
        self.0.len() / 8
    }

    /// Whether there are none.
    pub fn is_empty(self) -> bool {
        self.0.is_empty()
    }

    /// The offsets, in the frame's order.
    pub fn iter(self) -> impl Iterator<Item = u64> + 'a {
        self.0.chunks_exact(8).map(|chunk| {
            let mut word = [0u8; 8];
            word.copy_from_slice(chunk);
            u64::from_le_bytes(word)
        })
    }
}

/// A transaction or a reply as a process sends it (`BC_TRANSACTION`,
/// `BC_REPLY`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Outgoing<'a> {
    /// The target, as a handle of the sender. A reply has no target: 0.
    pub handle: u32,
    /// The transaction code.
    pub code: u32,
    /// `TF_*` flags.
    pub flags: u32,
    /// The parcel's bytes.
    pub data: &'a [u8],
    /// Where the objects are in `data`.
    pub offsets: Offsets<'a>,
    /// The file descriptors sent with the frame.
    pub fd_count: u16,
}

/// A transaction or a reply as the broker delivers it (`BR_TRANSACTION`,
/// `BR_REPLY`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Incoming<'a> {
    /// The broker's number for this delivery, returned in
    /// [`ToBroker::FreeBuffer`] when the receiver is done with the data, or
    /// [`NOTHING_TO_RETURN`].
    pub buffer: u64,
    /// The local object the transaction is for. Zeroes in a reply.
    pub target: Node,
    /// The transaction code.
    pub code: u32,
    /// `TF_*` flags.
    pub flags: u32,
    /// The caller's process id, 0 for a oneway transaction and for a reply.
    pub sender_pid: i32,
    /// The caller's effective user id, as the socket reported it when the
    /// caller connected.
    pub sender_euid: u32,
    /// The parcel's bytes, handles already the receiver's.
    pub data: &'a [u8],
    /// Where the objects are in `data`.
    pub offsets: Offsets<'a>,
    /// The file descriptors that arrive with the frame.
    pub fd_count: u16,
}

/// A frame a process sends.
///
/// The first group goes on the process's connection. [`Hello`](Self::Hello)
/// is its first frame; [`SetContextManager`](Self::SetContextManager) and
/// [`NodeInfoForRef`](Self::NodeInfoForRef) are each answered on the same
/// connection before the next frame is sent. The rest go on a thread's
/// connection; those that need no thread (the reference counts,
/// [`FreeBuffer`](Self::FreeBuffer), the death frames) are taken on the
/// process's connection too, for a thread that has closed its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToBroker<'a> {
    /// The connection's first frame: the version the process speaks and the
    /// most bytes of undelivered and unreturned transactions it wants held
    /// for it, the receive mapping's size on the kernel path.
    Hello {
        /// [`VERSION`].
        version: u32,
        /// The limit asked for; the broker grants at most
        /// [`MAX_RECEIVE_LIMIT`].
        receive_limit: u32,
    },
    /// `BINDER_SET_MAX_THREADS`: how many threads the broker may ask the
    /// process to start.
    SetMaxThreads(u32),
    /// A thread's connection, the other end of which is the frame's one
    /// file descriptor.
    AddThread,
    /// `BINDER_SET_CONTEXT_MGR_EXT`: this process answers handle 0. `flags`
    /// are the `FLAT_BINDER_FLAG_*` of its object.
    SetContextManager {
        /// `flat_binder_object.flags`.
        flags: u32,
    },
    /// `BINDER_GET_NODE_INFO_FOR_REF`, which only the context manager may
    /// ask.
    NodeInfoForRef {
        /// The handle whose node is counted.
        handle: u32,
    },
    /// What the broker holds, as text for a person to read: its processes
    /// and what each has. The driver's `stats` file in binderfs. Answered
    /// with [`FromBroker::State`]; only the context manager may ask, as
    /// with [`NodeInfoForRef`](Self::NodeInfoForRef).
    State,
    /// `BC_ENTER_LOOPER`.
    EnterLooper,
    /// `BC_REGISTER_LOOPER`.
    RegisterLooper,
    /// `BC_EXIT_LOOPER`.
    ExitLooper,
    /// The thread reads next, having sent everything before this frame.
    ///
    /// The broker gives work that is for any thread of a process only to
    /// one that waits with nothing unread, as the driver gives it only to
    /// a thread whose own queue is empty. A frame the broker sent while
    /// this one was on its way leaves `consumed` behind what the broker
    /// has sent, and the thread is then not counted as waiting until its
    /// next `Wait`.
    Wait {
        /// The frames the thread has read from this connection so far,
        /// [`FromBroker::ThreadOk`] included.
        consumed: u64,
    },
    /// `BC_TRANSACTION`.
    Transaction(Outgoing<'a>),
    /// `BC_REPLY`.
    Reply(Outgoing<'a>),
    /// `BC_FREE_BUFFER`, by [`Incoming::buffer`].
    FreeBuffer(u64),
    /// `BC_INCREFS` on a handle.
    IncRefs(u32),
    /// `BC_ACQUIRE` on a handle.
    Acquire(u32),
    /// `BC_RELEASE` on a handle.
    Release(u32),
    /// `BC_DECREFS` on a handle.
    DecRefs(u32),
    /// `BC_INCREFS_DONE`.
    IncRefsDone(Node),
    /// `BC_ACQUIRE_DONE`.
    AcquireDone(Node),
    /// `BC_REQUEST_DEATH_NOTIFICATION`.
    RequestDeathNotification {
        /// The handle watched.
        handle: u32,
        /// What [`FromBroker::DeadBinder`] will carry.
        cookie: u64,
    },
    /// `BC_CLEAR_DEATH_NOTIFICATION`.
    ClearDeathNotification {
        /// The handle watched.
        handle: u32,
        /// The cookie the request carried.
        cookie: u64,
    },
    /// `BC_DEAD_BINDER_DONE`.
    DeadBinderDone {
        /// The cookie of the [`FromBroker::DeadBinder`] this answers.
        cookie: u64,
    },
}

/// A frame the broker sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FromBroker<'a> {
    /// The answer to [`ToBroker::Hello`].
    HelloOk {
        /// [`VERSION`].
        version: u32,
        /// The limit granted.
        receive_limit: u32,
    },
    /// The first frame on a thread's connection: the broker has it.
    ThreadOk,
    /// The answer to [`ToBroker::SetContextManager`]: 0, or a negative
    /// errno in the numbering of Linux `asm-generic/errno.h`.
    Status(i32),
    /// The answer to [`ToBroker::NodeInfoForRef`].
    NodeInfo {
        /// 0, or a negative errno as in [`Status`](Self::Status); the
        /// counts are 0 when it is not 0.
        status: i32,
        /// Strong references to the node.
        strong: u32,
        /// Weak references to the node.
        weak: u32,
    },
    /// The answer to [`ToBroker::State`].
    State {
        /// 0, or a negative errno as in [`Status`](Self::Status); the text
        /// is empty when it is not 0.
        status: i32,
        /// UTF-8 lines. Their wording is for a person and is no interface.
        text: &'a [u8],
    },
    /// `BR_TRANSACTION_COMPLETE` for a [`ToBroker::Transaction`]: with its reply or what
    /// fails it for a call that waits for one, at once for a oneway call.
    ///
    /// A [`ToBroker::Reply`] has one only if it asks
    /// ([`REPLY_WANTS_COMPLETE`]). Nothing the broker decides about a reply
    /// changes what its sender does next, so the sender of one that does not
    /// ask makes the `BR_TRANSACTION_COMPLETE` itself, and neither side waits
    /// on a frame for it.
    TransactionComplete,
    /// `BR_DEAD_REPLY`.
    DeadReply,
    /// `BR_FAILED_REPLY`.
    FailedReply,
    /// `BR_ERROR`, with a negative errno as in [`Status`](Self::Status).
    Error(i32),
    /// `BR_SPAWN_LOOPER`.
    SpawnLooper,
    /// `BR_TRANSACTION`.
    Transaction(Incoming<'a>),
    /// `BR_REPLY`.
    Reply(Incoming<'a>),
    /// `BR_INCREFS` on a local object.
    IncRefs(Node),
    /// `BR_ACQUIRE` on a local object.
    Acquire(Node),
    /// `BR_RELEASE` on a local object.
    Release(Node),
    /// `BR_DECREFS` on a local object.
    DecRefs(Node),
    /// `BR_DEAD_BINDER`.
    DeadBinder {
        /// The cookie of the request.
        cookie: u64,
    },
    /// `BR_CLEAR_DEATH_NOTIFICATION_DONE`.
    ClearDeathNotificationDone {
        /// The cookie of the request.
        cookie: u64,
    },
}

/// A body read field by field; `end` refuses what is left over.
struct Body<'a> {
    bytes: &'a [u8],
    op: u16,
}

impl<'a> Body<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8], WireError> {
        if self.bytes.len() < len {
            return Err(WireError::BadLength { op: self.op });
        }
        let (head, rest) = self.bytes.split_at(len);
        self.bytes = rest;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], WireError> {
        let mut array = [0u8; N];
        array.copy_from_slice(self.take(N)?);
        Ok(array)
    }

    fn u32(&mut self) -> Result<u32, WireError> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    fn i32(&mut self) -> Result<i32, WireError> {
        Ok(i32::from_le_bytes(self.array()?))
    }

    fn u64(&mut self) -> Result<u64, WireError> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    fn node(&mut self) -> Result<Node, WireError> {
        Ok(Node {
            ptr: self.u64()?,
            cookie: self.u64()?,
        })
    }

    /// The data and the offsets that close a transaction's body.
    fn payload(
        &mut self,
        data_len: u32,
        offsets: u32,
    ) -> Result<(&'a [u8], Offsets<'a>), WireError> {
        let data = self.take(data_len as usize)?;
        let offsets = (offsets as usize)
            .checked_mul(8)
            .ok_or(WireError::BadLength { op: self.op })?;
        Ok((data, Offsets(self.take(offsets)?)))
    }

    fn end(self) -> Result<(), WireError> {
        if self.bytes.is_empty() {
            Ok(())
        } else {
            Err(WireError::BadLength { op: self.op })
        }
    }
}

/// Appends one frame: the header, then what `body` writes.
fn frame(
    out: &mut Vec<u8>,
    op: u16,
    fd_count: usize,
    body: impl FnOnce(&mut Vec<u8>),
) -> Result<(), WireError> {
    let Ok(fds) = u16::try_from(fd_count) else {
        return Err(WireError::BadFdCount { op, fd_count });
    };
    if fd_count > MAX_FDS {
        return Err(WireError::BadFdCount { op, fd_count });
    }
    let start = out.len();
    out.extend_from_slice(&[0u8; HEADER_LEN]);
    body(out);
    let body_len = out.len() - start - HEADER_LEN;
    let Some(len) = u32::try_from(body_len)
        .ok()
        .filter(|_| body_len <= MAX_BODY)
    else {
        out.truncate(start);
        return Err(WireError::BodyTooLarge(body_len));
    };
    out[start..start + HEADER_LEN].copy_from_slice(
        &Header {
            body_len: len,
            op,
            fd_count: fds,
        }
        .encode(),
    );
    Ok(())
}

fn put_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_node(out: &mut Vec<u8>, node: Node) {
    put_u64(out, node.ptr);
    put_u64(out, node.cookie);
}

/// A payload whose two lengths fit their fields and whose sum fits a body.
fn payload_lengths(
    op: u16,
    fixed: usize,
    data: &[u8],
    offsets: Offsets<'_>,
) -> Result<(u32, u32), WireError> {
    let total = fixed + data.len() + offsets.as_le_bytes().len();
    match (u32::try_from(data.len()), u32::try_from(offsets.len())) {
        (Ok(data_len), Ok(count)) if total <= MAX_BODY => Ok((data_len, count)),
        (Ok(_), Ok(_)) => Err(WireError::BodyTooLarge(total)),
        _ => Err(WireError::BadLength { op }),
    }
}

fn no_fds(header: Header) -> Result<(), WireError> {
    if header.fd_count == 0 {
        Ok(())
    } else {
        Err(WireError::BadFdCount {
            op: header.op,
            fd_count: usize::from(header.fd_count),
        })
    }
}

impl<'a> ToBroker<'a> {
    /// Reads the frame whose header is `header` and whose body is `body`.
    ///
    /// # Errors
    ///
    /// [`WireError::UnknownOp`]; [`WireError::BadLength`] when `body` is not
    /// `header.body_len` bytes of this op's fields; [`WireError::BadFdCount`]
    /// when the op carries another number of descriptors.
    pub fn decode(header: Header, body: &'a [u8]) -> Result<Self, WireError> {
        let op = header.op;
        if body.len() != header.body_len as usize {
            return Err(WireError::BadLength { op });
        }
        let mut body = Body { bytes: body, op };
        let frame = match op {
            op::TRANSACTION | op::REPLY => {
                let handle = body.u32()?;
                let code = body.u32()?;
                let flags = body.u32()?;
                let data_len = body.u32()?;
                let offsets = body.u32()?;
                let _reserved = body.u32()?;
                let (data, offsets) = body.payload(data_len, offsets)?;
                let outgoing = Outgoing {
                    handle,
                    code,
                    flags,
                    data,
                    offsets,
                    fd_count: header.fd_count,
                };
                body.end()?;
                return Ok(if op == op::TRANSACTION {
                    ToBroker::Transaction(outgoing)
                } else {
                    ToBroker::Reply(outgoing)
                });
            }
            op::ADD_THREAD => {
                if header.fd_count != 1 {
                    return Err(WireError::BadFdCount {
                        op,
                        fd_count: usize::from(header.fd_count),
                    });
                }
                body.end()?;
                return Ok(ToBroker::AddThread);
            }
            op::HELLO => ToBroker::Hello {
                version: body.u32()?,
                receive_limit: body.u32()?,
            },
            op::SET_MAX_THREADS => ToBroker::SetMaxThreads(body.u32()?),
            op::SET_CONTEXT_MANAGER => ToBroker::SetContextManager { flags: body.u32()? },
            op::NODE_INFO_FOR_REF => ToBroker::NodeInfoForRef {
                handle: body.u32()?,
            },
            op::STATE => ToBroker::State,
            op::ENTER_LOOPER => ToBroker::EnterLooper,
            op::REGISTER_LOOPER => ToBroker::RegisterLooper,
            op::EXIT_LOOPER => ToBroker::ExitLooper,
            op::WAIT => ToBroker::Wait {
                consumed: body.u64()?,
            },
            op::FREE_BUFFER => ToBroker::FreeBuffer(body.u64()?),
            op::INCREFS => ToBroker::IncRefs(body.u32()?),
            op::ACQUIRE => ToBroker::Acquire(body.u32()?),
            op::RELEASE => ToBroker::Release(body.u32()?),
            op::DECREFS => ToBroker::DecRefs(body.u32()?),
            op::INCREFS_DONE => ToBroker::IncRefsDone(body.node()?),
            op::ACQUIRE_DONE => ToBroker::AcquireDone(body.node()?),
            op::REQUEST_DEATH_NOTIFICATION | op::CLEAR_DEATH_NOTIFICATION => {
                let handle = body.u32()?;
                let _reserved = body.u32()?;
                let cookie = body.u64()?;
                if op == op::REQUEST_DEATH_NOTIFICATION {
                    ToBroker::RequestDeathNotification { handle, cookie }
                } else {
                    ToBroker::ClearDeathNotification { handle, cookie }
                }
            }
            op::DEAD_BINDER_DONE => ToBroker::DeadBinderDone {
                cookie: body.u64()?,
            },
            _ => return Err(WireError::UnknownOp(op)),
        };
        no_fds(header)?;
        body.end()?;
        Ok(frame)
    }

    /// Appends the frame to `out`; on an error `out` is as it was.
    ///
    /// # Errors
    ///
    /// [`WireError::BodyTooLarge`] for a transaction over [`MAX_BODY`], and
    /// [`WireError::BadFdCount`] for one with more than [`MAX_FDS`]
    /// descriptors.
    pub fn encode(&self, out: &mut Vec<u8>) -> Result<(), WireError> {
        match *self {
            ToBroker::Hello {
                version,
                receive_limit,
            } => frame(out, op::HELLO, 0, |out| {
                put_u32(out, version);
                put_u32(out, receive_limit);
            }),
            ToBroker::SetMaxThreads(threads) => {
                frame(out, op::SET_MAX_THREADS, 0, |out| put_u32(out, threads))
            }
            ToBroker::AddThread => frame(out, op::ADD_THREAD, 1, |_| {}),
            ToBroker::SetContextManager { flags } => {
                frame(out, op::SET_CONTEXT_MANAGER, 0, |out| put_u32(out, flags))
            }
            ToBroker::NodeInfoForRef { handle } => {
                frame(out, op::NODE_INFO_FOR_REF, 0, |out| put_u32(out, handle))
            }
            ToBroker::State => frame(out, op::STATE, 0, |_| {}),
            ToBroker::EnterLooper => frame(out, op::ENTER_LOOPER, 0, |_| {}),
            ToBroker::RegisterLooper => frame(out, op::REGISTER_LOOPER, 0, |_| {}),
            ToBroker::ExitLooper => frame(out, op::EXIT_LOOPER, 0, |_| {}),
            ToBroker::Wait { consumed } => frame(out, op::WAIT, 0, |out| put_u64(out, consumed)),
            ToBroker::Transaction(outgoing) => encode_outgoing(out, op::TRANSACTION, outgoing),
            ToBroker::Reply(outgoing) => encode_outgoing(out, op::REPLY, outgoing),
            ToBroker::FreeBuffer(buffer) => {
                frame(out, op::FREE_BUFFER, 0, |out| put_u64(out, buffer))
            }
            ToBroker::IncRefs(handle) => frame(out, op::INCREFS, 0, |out| put_u32(out, handle)),
            ToBroker::Acquire(handle) => frame(out, op::ACQUIRE, 0, |out| put_u32(out, handle)),
            ToBroker::Release(handle) => frame(out, op::RELEASE, 0, |out| put_u32(out, handle)),
            ToBroker::DecRefs(handle) => frame(out, op::DECREFS, 0, |out| put_u32(out, handle)),
            ToBroker::IncRefsDone(node) => {
                frame(out, op::INCREFS_DONE, 0, |out| put_node(out, node))
            }
            ToBroker::AcquireDone(node) => {
                frame(out, op::ACQUIRE_DONE, 0, |out| put_node(out, node))
            }
            ToBroker::RequestDeathNotification { handle, cookie } => {
                frame(out, op::REQUEST_DEATH_NOTIFICATION, 0, |out| {
                    put_death(out, handle, cookie)
                })
            }
            ToBroker::ClearDeathNotification { handle, cookie } => {
                frame(out, op::CLEAR_DEATH_NOTIFICATION, 0, |out| {
                    put_death(out, handle, cookie)
                })
            }
            ToBroker::DeadBinderDone { cookie } => {
                frame(out, op::DEAD_BINDER_DONE, 0, |out| put_u64(out, cookie))
            }
        }
    }
}

fn put_death(out: &mut Vec<u8>, handle: u32, cookie: u64) {
    put_u32(out, handle);
    put_u32(out, 0);
    put_u64(out, cookie);
}

fn encode_outgoing(out: &mut Vec<u8>, op: u16, outgoing: Outgoing<'_>) -> Result<(), WireError> {
    let (data_len, offsets) = payload_lengths(op, OUTGOING_FIXED, outgoing.data, outgoing.offsets)?;
    let payload = outgoing.data.len() + outgoing.offsets.as_le_bytes().len();
    out.reserve(HEADER_LEN + OUTGOING_FIXED + payload);
    frame(out, op, usize::from(outgoing.fd_count), |out| {
        put_u32(out, outgoing.handle);
        put_u32(out, outgoing.code);
        put_u32(out, outgoing.flags);
        put_u32(out, data_len);
        put_u32(out, offsets);
        put_u32(out, 0);
        out.extend_from_slice(outgoing.data);
        out.extend_from_slice(outgoing.offsets.as_le_bytes());
    })
}

fn encode_incoming(out: &mut Vec<u8>, op: u16, incoming: Incoming<'_>) -> Result<(), WireError> {
    let (data_len, offsets) = payload_lengths(op, INCOMING_FIXED, incoming.data, incoming.offsets)?;
    let payload = incoming.data.len() + incoming.offsets.as_le_bytes().len();
    out.reserve(HEADER_LEN + INCOMING_FIXED + payload);
    frame(out, op, usize::from(incoming.fd_count), |out| {
        put_u64(out, incoming.buffer);
        put_node(out, incoming.target);
        put_u32(out, incoming.code);
        put_u32(out, incoming.flags);
        out.extend_from_slice(&incoming.sender_pid.to_le_bytes());
        put_u32(out, incoming.sender_euid);
        put_u32(out, data_len);
        put_u32(out, offsets);
        out.extend_from_slice(incoming.data);
        out.extend_from_slice(incoming.offsets.as_le_bytes());
    })
}

impl<'a> FromBroker<'a> {
    /// Reads the frame whose header is `header` and whose body is `body`.
    ///
    /// # Errors
    ///
    /// As [`ToBroker::decode`].
    pub fn decode(header: Header, body: &'a [u8]) -> Result<Self, WireError> {
        let op = header.op;
        if body.len() != header.body_len as usize {
            return Err(WireError::BadLength { op });
        }
        let mut body = Body { bytes: body, op };
        let frame = match op {
            op::INCOMING_TRANSACTION | op::INCOMING_REPLY => {
                let buffer = body.u64()?;
                let target = body.node()?;
                let code = body.u32()?;
                let flags = body.u32()?;
                let sender_pid = body.i32()?;
                let sender_euid = body.u32()?;
                let data_len = body.u32()?;
                let offsets = body.u32()?;
                let (data, offsets) = body.payload(data_len, offsets)?;
                let incoming = Incoming {
                    buffer,
                    target,
                    code,
                    flags,
                    sender_pid,
                    sender_euid,
                    data,
                    offsets,
                    fd_count: header.fd_count,
                };
                body.end()?;
                return Ok(if op == op::INCOMING_TRANSACTION {
                    FromBroker::Transaction(incoming)
                } else {
                    FromBroker::Reply(incoming)
                });
            }
            op::HELLO_OK => FromBroker::HelloOk {
                version: body.u32()?,
                receive_limit: body.u32()?,
            },
            op::THREAD_OK => FromBroker::ThreadOk,
            op::STATUS => FromBroker::Status(body.i32()?),
            op::NODE_INFO => FromBroker::NodeInfo {
                status: body.i32()?,
                strong: body.u32()?,
                weak: body.u32()?,
            },
            op::STATE_TEXT => {
                let status = body.i32()?;
                let len = body.u32()?;
                FromBroker::State {
                    status,
                    text: body.take(len as usize)?,
                }
            }
            op::TRANSACTION_COMPLETE => FromBroker::TransactionComplete,
            op::DEAD_REPLY => FromBroker::DeadReply,
            op::FAILED_REPLY => FromBroker::FailedReply,
            op::ERROR => FromBroker::Error(body.i32()?),
            op::SPAWN_LOOPER => FromBroker::SpawnLooper,
            op::NODE_INCREFS => FromBroker::IncRefs(body.node()?),
            op::NODE_ACQUIRE => FromBroker::Acquire(body.node()?),
            op::NODE_RELEASE => FromBroker::Release(body.node()?),
            op::NODE_DECREFS => FromBroker::DecRefs(body.node()?),
            op::DEAD_BINDER => FromBroker::DeadBinder {
                cookie: body.u64()?,
            },
            op::CLEAR_DEATH_NOTIFICATION_DONE => FromBroker::ClearDeathNotificationDone {
                cookie: body.u64()?,
            },
            _ => return Err(WireError::UnknownOp(op)),
        };
        no_fds(header)?;
        body.end()?;
        Ok(frame)
    }

    /// Appends the frame to `out`; on an error `out` is as it was.
    ///
    /// # Errors
    ///
    /// As [`ToBroker::encode`].
    pub fn encode(&self, out: &mut Vec<u8>) -> Result<(), WireError> {
        match *self {
            FromBroker::HelloOk {
                version,
                receive_limit,
            } => frame(out, op::HELLO_OK, 0, |out| {
                put_u32(out, version);
                put_u32(out, receive_limit);
            }),
            FromBroker::ThreadOk => frame(out, op::THREAD_OK, 0, |_| {}),
            FromBroker::Status(status) => frame(out, op::STATUS, 0, |out| {
                out.extend_from_slice(&status.to_le_bytes())
            }),
            FromBroker::NodeInfo {
                status,
                strong,
                weak,
            } => frame(out, op::NODE_INFO, 0, |out| {
                out.extend_from_slice(&status.to_le_bytes());
                put_u32(out, strong);
                put_u32(out, weak);
            }),
            FromBroker::State { status, text } => {
                let len =
                    u32::try_from(text.len()).map_err(|_| WireError::BodyTooLarge(text.len()))?;
                frame(out, op::STATE_TEXT, 0, |out| {
                    out.extend_from_slice(&status.to_le_bytes());
                    put_u32(out, len);
                    out.extend_from_slice(text);
                })
            }
            FromBroker::TransactionComplete => frame(out, op::TRANSACTION_COMPLETE, 0, |_| {}),
            FromBroker::DeadReply => frame(out, op::DEAD_REPLY, 0, |_| {}),
            FromBroker::FailedReply => frame(out, op::FAILED_REPLY, 0, |_| {}),
            FromBroker::Error(errno) => frame(out, op::ERROR, 0, |out| {
                out.extend_from_slice(&errno.to_le_bytes())
            }),
            FromBroker::SpawnLooper => frame(out, op::SPAWN_LOOPER, 0, |_| {}),
            FromBroker::Transaction(incoming) => {
                encode_incoming(out, op::INCOMING_TRANSACTION, incoming)
            }
            FromBroker::Reply(incoming) => encode_incoming(out, op::INCOMING_REPLY, incoming),
            FromBroker::IncRefs(node) => frame(out, op::NODE_INCREFS, 0, |out| put_node(out, node)),
            FromBroker::Acquire(node) => frame(out, op::NODE_ACQUIRE, 0, |out| put_node(out, node)),
            FromBroker::Release(node) => frame(out, op::NODE_RELEASE, 0, |out| put_node(out, node)),
            FromBroker::DecRefs(node) => frame(out, op::NODE_DECREFS, 0, |out| put_node(out, node)),
            FromBroker::DeadBinder { cookie } => {
                frame(out, op::DEAD_BINDER, 0, |out| put_u64(out, cookie))
            }
            FromBroker::ClearDeathNotificationDone { cookie } => {
                frame(out, op::CLEAR_DEATH_NOTIFICATION_DONE, 0, |out| {
                    put_u64(out, cookie)
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DATA: &[u8] = &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
    const WAIT: ToBroker<'static> = ToBroker::Wait { consumed: 3 };
    const OFFSETS: &[u8] = &[0, 0, 0, 0, 0, 0, 0, 0, 8, 0, 0, 0, 0, 0, 0, 0];

    fn offsets() -> Offsets<'static> {
        Offsets::from_le_bytes(OFFSETS).expect("16 bytes")
    }

    fn outgoing() -> Outgoing<'static> {
        Outgoing {
            handle: 7,
            code: 0x5f4e_4446,
            flags: 0x11,
            data: DATA,
            offsets: offsets(),
            fd_count: 2,
        }
    }

    fn incoming() -> Incoming<'static> {
        Incoming {
            buffer: 0x0102_0304_0506_0708,
            target: Node {
                ptr: 41,
                cookie: 42,
            },
            code: 3,
            flags: 1,
            sender_pid: -5,
            sender_euid: 1000,
            data: DATA,
            offsets: offsets(),
            fd_count: 1,
        }
    }

    fn every_to_broker() -> Vec<ToBroker<'static>> {
        let node = Node {
            ptr: u64::MAX,
            cookie: 1,
        };
        vec![
            ToBroker::Hello {
                version: VERSION,
                receive_limit: 1 << 20,
            },
            ToBroker::SetMaxThreads(15),
            ToBroker::AddThread,
            ToBroker::SetContextManager { flags: 0x100 },
            ToBroker::NodeInfoForRef { handle: 9 },
            ToBroker::State,
            ToBroker::EnterLooper,
            ToBroker::RegisterLooper,
            ToBroker::ExitLooper,
            WAIT,
            ToBroker::Transaction(outgoing()),
            ToBroker::Reply(Outgoing {
                handle: 0,
                offsets: Offsets::EMPTY,
                fd_count: 0,
                ..outgoing()
            }),
            ToBroker::FreeBuffer(u64::MAX),
            ToBroker::IncRefs(1),
            ToBroker::Acquire(2),
            ToBroker::Release(3),
            ToBroker::DecRefs(u32::MAX),
            ToBroker::IncRefsDone(node),
            ToBroker::AcquireDone(node),
            ToBroker::RequestDeathNotification {
                handle: 4,
                cookie: 5,
            },
            ToBroker::ClearDeathNotification {
                handle: 4,
                cookie: 5,
            },
            ToBroker::DeadBinderDone { cookie: 5 },
        ]
    }

    fn every_from_broker() -> Vec<FromBroker<'static>> {
        let node = Node {
            ptr: 1,
            cookie: u64::MAX,
        };
        vec![
            FromBroker::HelloOk {
                version: VERSION,
                receive_limit: MAX_RECEIVE_LIMIT,
            },
            FromBroker::ThreadOk,
            FromBroker::Status(-16),
            FromBroker::NodeInfo {
                status: 0,
                strong: 2,
                weak: 3,
            },
            FromBroker::State {
                status: 0,
                text: b"broker: 1 processes\n",
            },
            FromBroker::State {
                status: -1,
                text: b"",
            },
            FromBroker::TransactionComplete,
            FromBroker::DeadReply,
            FromBroker::FailedReply,
            FromBroker::Error(-22),
            FromBroker::SpawnLooper,
            FromBroker::Transaction(incoming()),
            FromBroker::Reply(Incoming {
                target: Node { ptr: 0, cookie: 0 },
                sender_pid: 0,
                ..incoming()
            }),
            FromBroker::IncRefs(node),
            FromBroker::Acquire(node),
            FromBroker::Release(node),
            FromBroker::DecRefs(node),
            FromBroker::DeadBinder { cookie: 6 },
            FromBroker::ClearDeathNotificationDone { cookie: 6 },
        ]
    }

    fn split(bytes: &[u8]) -> (Header, &[u8]) {
        let mut header = [0u8; HEADER_LEN];
        header.copy_from_slice(&bytes[..HEADER_LEN]);
        (
            Header::decode(header).expect("header"),
            &bytes[HEADER_LEN..],
        )
    }

    #[test]
    fn every_frame_a_process_sends_reads_back_as_written() {
        for frame in every_to_broker() {
            let mut bytes = vec![0xee];
            frame.encode(&mut bytes).expect("encode");
            let (header, body) = split(&bytes[1..]);
            assert_eq!(ToBroker::decode(header, body), Ok(frame));
        }
    }

    #[test]
    fn every_frame_the_broker_sends_reads_back_as_written() {
        for frame in every_from_broker() {
            let mut bytes = Vec::new();
            frame.encode(&mut bytes).expect("encode");
            let (header, body) = split(&bytes);
            assert_eq!(FromBroker::decode(header, body), Ok(frame));
        }
    }

    /// Two frames in one buffer: each header says where its own body ends.
    #[test]
    fn frames_written_back_to_back_are_read_one_by_one() {
        let mut bytes = Vec::new();
        ToBroker::Reply(outgoing())
            .encode(&mut bytes)
            .expect("encode");
        let first = bytes.len();
        WAIT.encode(&mut bytes).expect("encode");
        let (header, rest) = split(&bytes);
        assert_eq!(header.body_len as usize, first - HEADER_LEN);
        let (body, next) = rest.split_at(header.body_len as usize);
        assert_eq!(
            ToBroker::decode(header, body),
            Ok(ToBroker::Reply(outgoing()))
        );
        let (header, body) = split(next);
        assert_eq!(ToBroker::decode(header, body), Ok(WAIT));
    }

    #[test]
    fn the_layout_is_little_endian_and_fixed() {
        let mut bytes = Vec::new();
        ToBroker::Acquire(0x0102_0304)
            .encode(&mut bytes)
            .expect("encode");
        assert_eq!(bytes, [4, 0, 0, 0, 0x18, 0, 0, 0, 4, 3, 2, 1]);

        bytes.clear();
        ToBroker::Transaction(Outgoing {
            handle: 1,
            code: 2,
            flags: 3,
            data: &[0xaa, 0xbb],
            offsets: Offsets::from_le_bytes(&[9, 0, 0, 0, 0, 0, 0, 0]).expect("8 bytes"),
            fd_count: 1,
        })
        .encode(&mut bytes)
        .expect("encode");
        #[rustfmt::skip]
        assert_eq!(bytes, [
            34, 0, 0, 0, 0x14, 0, 1, 0,
            1, 0, 0, 0, 2, 0, 0, 0, 3, 0, 0, 0,
            2, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0,
            0xaa, 0xbb,
            9, 0, 0, 0, 0, 0, 0, 0,
        ]);

        bytes.clear();
        FromBroker::DeadBinder {
            cookie: 0x0102_0304_0506_0708,
        }
        .encode(&mut bytes)
        .expect("encode");
        assert_eq!(bytes, [8, 0, 0, 0, 0x9b, 0, 0, 0, 8, 7, 6, 5, 4, 3, 2, 1]);
    }

    /// A body one byte short or one byte long is refused for every op.
    #[test]
    fn a_body_of_another_length_is_refused() {
        for frame in every_to_broker() {
            let mut bytes = Vec::new();
            frame.encode(&mut bytes).expect("encode");
            let (header, body) = split(&bytes);
            let wrong = WireError::BadLength { op: header.op };
            let mut long = body.to_vec();
            long.push(0);
            let longer = Header {
                body_len: header.body_len + 1,
                ..header
            };
            assert_eq!(
                ToBroker::decode(longer, &long),
                Err(wrong),
                "{frame:?} with a byte more"
            );
            assert_eq!(
                ToBroker::decode(header, &long),
                Err(wrong),
                "{frame:?} past its header"
            );
            if let Some(short) = body.len().checked_sub(1) {
                let shorter = Header {
                    body_len: header.body_len - 1,
                    ..header
                };
                assert_eq!(
                    ToBroker::decode(shorter, &body[..short]),
                    Err(wrong),
                    "{frame:?} with a byte less"
                );
            }
        }
        for frame in every_from_broker() {
            let mut bytes = Vec::new();
            frame.encode(&mut bytes).expect("encode");
            let (header, body) = split(&bytes);
            let wrong = WireError::BadLength { op: header.op };
            let mut long = body.to_vec();
            long.push(0);
            let longer = Header {
                body_len: header.body_len + 1,
                ..header
            };
            assert_eq!(
                FromBroker::decode(longer, &long),
                Err(wrong),
                "{frame:?} with a byte more"
            );
            if let Some(short) = body.len().checked_sub(1) {
                let shorter = Header {
                    body_len: header.body_len - 1,
                    ..header
                };
                assert_eq!(
                    FromBroker::decode(shorter, &body[..short]),
                    Err(wrong),
                    "{frame:?} with a byte less"
                );
            }
        }
    }

    /// The two lengths inside a transaction are checked against the body, not trusted.
    #[test]
    fn a_transaction_whose_lengths_overrun_its_body_is_refused() {
        let mut bytes = Vec::new();
        ToBroker::Transaction(outgoing())
            .encode(&mut bytes)
            .expect("encode");
        let (header, body) = split(&bytes);
        for (at, value) in [
            (12, u32::MAX),
            (12, DATA.len() as u32 + 1),
            (16, u32::MAX),
            (16, 3),
        ] {
            let mut body = body.to_vec();
            body[at..at + 4].copy_from_slice(&value.to_le_bytes());
            assert_eq!(
                ToBroker::decode(header, &body),
                Err(WireError::BadLength { op: header.op }),
                "field at {at} set to {value}"
            );
        }
    }

    #[test]
    fn a_frame_carries_the_descriptors_its_op_allows() {
        let mut bytes = Vec::new();
        WAIT.encode(&mut bytes).expect("encode");
        let (header, body) = split(&bytes);
        let with_fd = Header {
            fd_count: 1,
            ..header
        };
        assert_eq!(
            ToBroker::decode(with_fd, body),
            Err(WireError::BadFdCount {
                op: header.op,
                fd_count: 1
            })
        );

        bytes.clear();
        ToBroker::AddThread.encode(&mut bytes).expect("encode");
        let (header, body) = split(&bytes);
        assert_eq!(header.fd_count, 1);
        for fd_count in [0, 2] {
            let other = Header { fd_count, ..header };
            assert_eq!(
                ToBroker::decode(other, body),
                Err(WireError::BadFdCount {
                    op: header.op,
                    fd_count: usize::from(fd_count)
                })
            );
        }

        bytes.clear();
        FromBroker::SpawnLooper.encode(&mut bytes).expect("encode");
        let (header, body) = split(&bytes);
        let with_fd = Header {
            fd_count: 1,
            ..header
        };
        assert_eq!(
            FromBroker::decode(with_fd, body),
            Err(WireError::BadFdCount {
                op: header.op,
                fd_count: 1
            })
        );
    }

    #[test]
    fn a_header_over_a_limit_is_refused_before_its_body_is_read() {
        let body = Header {
            body_len: MAX_BODY as u32 + 1,
            op: 0x14,
            fd_count: 0,
        };
        assert_eq!(
            Header::decode(body.encode()),
            Err(WireError::BodyTooLarge(MAX_BODY + 1))
        );
        let at_limit = Header {
            body_len: MAX_BODY as u32,
            op: 0x14,
            fd_count: MAX_FDS as u16,
        };
        assert_eq!(Header::decode(at_limit.encode()), Ok(at_limit));
        let fds = Header {
            body_len: 0,
            op: 0x14,
            fd_count: MAX_FDS as u16 + 1,
        };
        assert_eq!(
            Header::decode(fds.encode()),
            Err(WireError::BadFdCount {
                op: 0x14,
                fd_count: MAX_FDS + 1
            })
        );
    }

    /// An op of the other direction, and one no direction has, are both unknown.
    #[test]
    fn an_op_of_the_other_direction_is_unknown() {
        let mut bytes = Vec::new();
        FromBroker::SpawnLooper.encode(&mut bytes).expect("encode");
        let (header, body) = split(&bytes);
        assert_eq!(
            ToBroker::decode(header, body),
            Err(WireError::UnknownOp(header.op))
        );

        bytes.clear();
        WAIT.encode(&mut bytes).expect("encode");
        let (header, body) = split(&bytes);
        assert_eq!(
            FromBroker::decode(header, body),
            Err(WireError::UnknownOp(header.op))
        );

        let nothing = Header {
            body_len: 0,
            op: 0x7f,
            fd_count: 0,
        };
        assert_eq!(
            ToBroker::decode(nothing, &[]),
            Err(WireError::UnknownOp(0x7f))
        );
        assert_eq!(
            FromBroker::decode(nothing, &[]),
            Err(WireError::UnknownOp(0x7f))
        );
    }

    #[test]
    fn a_frame_that_cannot_be_written_leaves_the_buffer_as_it_was() {
        let big = vec![0u8; MAX_BODY];
        let mut bytes = vec![1, 2, 3];
        let too_large = ToBroker::Transaction(Outgoing {
            data: &big,
            ..outgoing()
        });
        assert!(matches!(
            too_large.encode(&mut bytes),
            Err(WireError::BodyTooLarge(_))
        ));
        assert_eq!(bytes, [1, 2, 3]);

        let too_many = ToBroker::Transaction(Outgoing {
            fd_count: MAX_FDS as u16 + 1,
            ..outgoing()
        });
        assert_eq!(
            too_many.encode(&mut bytes),
            Err(WireError::BadFdCount {
                op: 0x14,
                fd_count: MAX_FDS + 1
            })
        );
        assert_eq!(bytes, [1, 2, 3]);

        // The largest transaction a process can be sent fits a frame.
        let most = vec![0u8; MAX_RECEIVE_LIMIT as usize];
        bytes.clear();
        FromBroker::Transaction(Incoming {
            data: &most,
            offsets: Offsets::EMPTY,
            ..incoming()
        })
        .encode(&mut bytes)
        .expect("a full receive limit fits");
        assert_eq!(bytes.len(), HEADER_LEN + MAX_BODY);
    }

    #[test]
    fn offsets_are_whole_words() {
        assert!(Offsets::from_le_bytes(&[0; 7]).is_none());
        assert!(Offsets::EMPTY.is_empty());
        let offsets = offsets();
        assert_eq!(offsets.len(), 2);
        assert_eq!(offsets.iter().collect::<Vec<_>>(), [0, 8]);
    }

    /// What `fuzz/fuzz_targets/broker_wire_decode.rs` checks, on bytes this test makes itself.
    #[test]
    fn damaged_frames_are_refused_or_read_back_the_same() {
        let mut frames: Vec<Vec<u8>> = Vec::new();
        for frame in every_to_broker() {
            let mut bytes = Vec::new();
            frame.encode(&mut bytes).expect("encode");
            frames.push(bytes);
        }
        for frame in every_from_broker() {
            let mut bytes = Vec::new();
            frame.encode(&mut bytes).expect("encode");
            frames.push(bytes);
        }
        // xorshift64: the same damage on every run.
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for round in 0..20_000 {
            let mut bytes = frames[round % frames.len()].clone();
            for _ in 0..=(next() % 3) {
                let at = next() as usize % bytes.len();
                bytes[at] = next() as u8;
            }
            if next() % 4 == 0 {
                bytes.truncate(next() as usize % (bytes.len() + 1));
            }
            let Some(header) = bytes.first_chunk::<HEADER_LEN>() else {
                continue;
            };
            let Ok(header) = Header::decode(*header) else {
                continue;
            };
            let Some(body) = bytes.get(HEADER_LEN..HEADER_LEN + header.body_len as usize) else {
                continue;
            };
            if let Ok(frame) = ToBroker::decode(header, body) {
                let mut written = Vec::new();
                frame.encode(&mut written).expect("a decoded frame fits");
                let (again, body) = split(&written);
                assert_eq!(ToBroker::decode(again, body), Ok(frame));
            }
            if let Ok(frame) = FromBroker::decode(header, body) {
                let mut written = Vec::new();
                frame.encode(&mut written).expect("a decoded frame fits");
                let (again, body) = split(&written);
                assert_eq!(FromBroker::decode(again, body), Ok(frame));
            }
        }
    }
}
