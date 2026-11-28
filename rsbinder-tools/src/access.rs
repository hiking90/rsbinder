// Copyright 2022 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The `--mode`, `--owner` and `--group` arguments of the commands that
//! create what a process opens to speak binder: `rsb_device`'s device node
//! and `rsb_hub --socket`'s socket. One reading of them, so the two agree.

use crate::nss::{NssError, MAX_ID};

/// Octal permission bits, `777` at most.
///
/// # Errors
///
/// A message for the command line: not octal digits, or set-uid, set-gid or
/// sticky bits, which mean nothing here and are the shape of a typo.
pub fn parse_mode(spec: &str) -> Result<u32, String> {
    let digits = spec
        .strip_prefix("0o")
        .or_else(|| spec.strip_prefix("0O"))
        .unwrap_or(spec);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit() && b < b'8') {
        return Err(format!("mode must be octal digits, got {spec:?}"));
    }
    let mode = u32::from_str_radix(digits, 8).map_err(|e| format!("invalid mode {spec:?}: {e}"))?;
    if mode > 0o777 {
        return Err(format!(
            "mode {spec:?} out of range: set-uid/set-gid/sticky bits are not \
             accepted on a device node (max 777)"
        ));
    }
    Ok(mode)
}

/// `id` as chown(2) can set it.
///
/// # Errors
///
/// A name the database maps to `(uid_t)-1`, which chown(2) reads as "leave
/// unchanged".
pub fn chown_id(kind: &str, spec: &str, id: u32) -> Result<u32, String> {
    if id > MAX_ID {
        return Err(format!(
            "{spec:?} has {kind} {id}, which chown(2) reads as \"leave unchanged\""
        ));
    }
    Ok(id)
}

/// A failed name lookup, with the way around a name the database does not have.
pub fn lookup_error(err: NssError, kind: &str, id: &str) -> String {
    match err {
        NssError::OutOfRange { .. } => err.to_string(),
        _ => {
            format!("{err}\nA {kind} absent from the {kind} database can be given by numeric {id}.")
        }
    }
}
