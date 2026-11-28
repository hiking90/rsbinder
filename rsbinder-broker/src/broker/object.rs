// Copyright 2026 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The objects in a parcel: the driver's `flat_binder_object`, 24 bytes with
//! every field little-endian.
//!
//! ```text
//! offset  size  field
//!      0     4  type     BINDER_TYPE_*
//!      4     4  flags    FLAT_BINDER_FLAG_*, kept as sent
//!      8     8  binder   a local object's first name, or in the low 4 bytes its handle
//!     16     8  cookie   a local object's second name
//! ```

use crate::wire::Node;

/// `sizeof(struct flat_binder_object)`, and of `binder_fd_object`.
pub(super) const SIZE: usize = 24;

/// `B_PACK_CHARS(a, b, c, B_TYPE_LARGE)`.
const fn pack(a: u8, b: u8, c: u8) -> u32 {
    ((a as u32) << 24) | ((b as u32) << 16) | ((c as u32) << 8) | 0x85
}

const TYPE_BINDER: u32 = pack(b's', b'b', b'*');
const TYPE_WEAK_BINDER: u32 = pack(b'w', b'b', b'*');
const TYPE_HANDLE: u32 = pack(b's', b'h', b'*');
const TYPE_WEAK_HANDLE: u32 = pack(b'w', b'h', b'*');
const TYPE_FD: u32 = pack(b'f', b'd', b'*');

/// What an object is to the process whose parcel holds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Object {
    /// An object of that process: `BINDER_TYPE_BINDER`, or `_WEAK_BINDER` when not `strong`.
    Binder { strong: bool, name: Node },
    /// An object of another: `BINDER_TYPE_HANDLE`, or `_WEAK_HANDLE` when not `strong`.
    Handle { strong: bool, handle: u32 },
    /// `BINDER_TYPE_FD`.
    Fd,
}

fn word(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(*data.get(at..)?.first_chunk()?))
}

fn long(data: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(*data.get(at..)?.first_chunk()?))
}

/// `binder_get_object`: the object at `offset`, a multiple of 4, if whole and of a type carried.
pub(super) fn read(data: &[u8], offset: u64) -> Option<Object> {
    let at = usize::try_from(offset).ok()?;
    if at % 4 != 0 || data.len().checked_sub(SIZE)? < at {
        return None;
    }
    let kind = word(data, at)?;
    let strong = kind == TYPE_BINDER || kind == TYPE_HANDLE;
    match kind {
        TYPE_BINDER | TYPE_WEAK_BINDER => Some(Object::Binder {
            strong,
            name: Node {
                ptr: long(data, at + 8)?,
                cookie: long(data, at + 16)?,
            },
        }),
        TYPE_HANDLE | TYPE_WEAK_HANDLE => Some(Object::Handle {
            strong,
            handle: word(data, at + 8)?,
        }),
        TYPE_FD => Some(Object::Fd),
        // `BINDER_TYPE_PTR` and `_FDA` are the scatter-gather objects, which no frame carries.
        _ => None,
    }
}

/// The flags of the object at `offset`, one that [`read`] took.
pub(super) fn flags(data: &[u8], offset: u64) -> u32 {
    let at = usize::try_from(offset)
        .ok()
        .and_then(|at| at.checked_add(4));
    at.and_then(|at| word(data, at)).unwrap_or(0)
}

/// Makes the object at `offset`, one that [`read`] took, into `object`. Its flags stay.
pub(super) fn write(data: &mut [u8], offset: u64, object: Object) {
    let (kind, value, cookie) = match object {
        Object::Binder { strong: true, name } => (TYPE_BINDER, name.ptr, name.cookie),
        Object::Binder {
            strong: false,
            name,
        } => (TYPE_WEAK_BINDER, name.ptr, name.cookie),
        Object::Handle {
            strong: true,
            handle,
        } => (TYPE_HANDLE, u64::from(handle), 0),
        Object::Handle {
            strong: false,
            handle,
        } => (TYPE_WEAK_HANDLE, u64::from(handle), 0),
        Object::Fd => return,
    };
    let Ok(at) = usize::try_from(offset) else {
        return;
    };
    let Some(bytes) = data
        .get_mut(at..)
        .and_then(|rest| rest.first_chunk_mut::<SIZE>())
    else {
        return;
    };
    let (head, rest) = bytes.split_at_mut(4);
    head.copy_from_slice(&kind.to_le_bytes());
    let (_flags, rest) = rest.split_at_mut(4);
    let (binder, tail) = rest.split_at_mut(8);
    binder.copy_from_slice(&value.to_le_bytes());
    tail.copy_from_slice(&cookie.to_le_bytes());
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// An object's 24 bytes, with `flags` in its second word.
    pub(in crate::broker) fn bytes(object: Object, flags: u32) -> [u8; SIZE] {
        let mut out = [0u8; SIZE];
        // Any type `read` takes, so that `write` has an object to remake.
        out[..4].copy_from_slice(&TYPE_FD.to_le_bytes());
        out[4..8].copy_from_slice(&flags.to_le_bytes());
        match object {
            Object::Fd => {}
            other => write(&mut out, 0, other),
        }
        out
    }

    /// 24 bytes of a type no frame carries.
    pub(in crate::broker) fn unknown() -> [u8; SIZE] {
        let mut out = [0u8; SIZE];
        out[..4].copy_from_slice(&pack(b'p', b't', b'*').to_le_bytes());
        out
    }

    #[test]
    fn the_type_words_are_the_drivers() {
        assert_eq!(TYPE_BINDER, 0x7362_2a85);
        assert_eq!(TYPE_WEAK_BINDER, 0x7762_2a85);
        assert_eq!(TYPE_HANDLE, 0x7368_2a85);
        assert_eq!(TYPE_WEAK_HANDLE, 0x7768_2a85);
        assert_eq!(TYPE_FD, 0x6664_2a85);
    }

    #[test]
    fn an_object_is_read_where_it_is_whole_and_aligned() {
        let name = Node {
            ptr: 0x1122_3344_5566_7788,
            cookie: 0x99aa_bbcc_ddee_ff00,
        };
        let binder = Object::Binder { strong: true, name };
        let mut data = vec![0u8; 4];
        data.extend_from_slice(&bytes(binder, 0x17f));
        assert_eq!(read(&data, 4), Some(binder));
        assert_eq!(read(&data, 0), None, "four bytes of zeroes are no type");
        assert_eq!(read(&data, 8), None, "the object would run past the end");
        assert_eq!(read(&data, 2), None, "not a multiple of 4");
        assert_eq!(read(&data, u64::MAX), None);
        assert_eq!(read(&data[..27], 4), None, "one byte short");
        assert_eq!(read(&unknown(), 0), None);
        assert_eq!(read(&bytes(Object::Fd, 0), 0), Some(Object::Fd));
    }

    #[test]
    fn a_rewrite_keeps_the_flags_and_clears_what_the_new_type_has_not() {
        let name = Node { ptr: 7, cookie: 9 };
        let mut data = bytes(Object::Binder { strong: true, name }, 0x17f);
        let handle = Object::Handle {
            strong: true,
            handle: 0xdead_beef,
        };
        write(&mut data, 0, handle);
        assert_eq!(read(&data, 0), Some(handle));
        assert_eq!(data[4..8], 0x17fu32.to_le_bytes());
        assert_eq!(
            data[12..],
            [0u8; 12],
            "the handle's high half and the cookie"
        );

        let weak = Object::Binder {
            strong: false,
            name,
        };
        write(&mut data, 0, weak);
        assert_eq!(read(&data, 0), Some(weak));
        let weak = Object::Handle {
            strong: false,
            handle: 3,
        };
        write(&mut data, 0, weak);
        assert_eq!(read(&data, 0), Some(weak));
        // Out of range: nothing is written.
        write(&mut data, 8, handle);
        assert_eq!(read(&data, 0), Some(weak));
    }
}
