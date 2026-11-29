// Copyright 2026 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Errnos `rustix` names on some unixes only, as `None` elsewhere so `error.rs` holds no `cfg`.

use rustix::io::Errno;

macro_rules! named_on_linux_android_apple {
    ($($name:ident),* $(,)?) => {$(
        #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
        pub(crate) const $name: Option<Errno> = Some(Errno::$name);
        #[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
        pub(crate) const $name: Option<Errno> = None;
    )*};
}

named_on_linux_android_apple!(NOSTR, NODATA, TIME, NOSR, OWNERDEAD, NOTRECOVERABLE);
