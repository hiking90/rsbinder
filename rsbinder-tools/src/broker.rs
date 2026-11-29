// Copyright 2022 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The user-space broker `rsb_hub --socket` runs where there is no binder
//! device (plan 21): the socket it listens on, and the thread that serves it.
//!
//! The socket's mode and owner are the gate a device node's are: a process
//! that cannot connect cannot speak binder to this hub. [`bind`] never leaves
//! the socket open to more than the mode asked for, at any moment: it is
//! bound inside a directory only this process can enter, given its owner and
//! mode there, and moved to its path with `rename(2)`. The process's umask
//! is not touched, so it is safe beside threads that create files.

use std::io;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;

/// The mode of a socket nobody asked a mode for: its owner alone, as `rsb_device`'s default.
pub const DEFAULT_SOCKET_MODE: u32 = 0o600;

/// Who may connect to the socket [`bind`] creates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Access {
    /// Permission bits, `0o777` at most.
    pub mode: u32,
    /// The owner to give it, or `None` to leave the creator's.
    pub uid: Option<u32>,
    /// The group to give it, or `None` to leave the creator's.
    pub gid: Option<u32>,
}

impl Default for Access {
    fn default() -> Self {
        Self {
            mode: DEFAULT_SOCKET_MODE,
            uid: None,
            gid: None,
        }
    }
}

/// Removes what a broker that ended left at `path`, and refuses anything else there.
fn clear_stale(path: &Path) -> io::Result<()> {
    let kind = match std::fs::symlink_metadata(path) {
        Ok(found) => found.file_type(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if !kind.is_socket() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} exists and is not a socket", path.display()),
        ));
    }
    match UnixStream::connect(path) {
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            format!("a broker is already serving {}", path.display()),
        )),
        Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => std::fs::remove_file(path),
        Err(e) => Err(e),
    }
}

/// Listens on `path` with `access`, replacing the socket of a broker that ended.
///
/// The parent directory is created (`0755`) when it is absent. The socket is
/// bound in a directory of its own beside `path`, `0700`, so a path one
/// component longer than `path` has to fit a socket address.
///
/// # Errors
///
/// `AddrInUse` when a broker is serving `path`, `AlreadyExists` when `path`
/// is something other than a socket, and whatever the system calls return.
pub fn bind(path: &Path, access: Access) -> io::Result<UnixListener> {
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    std::fs::create_dir_all(parent)?;
    clear_stale(path)?;

    let hold = parent.join(format!(".rsb-{}", std::process::id()));
    // What a process of this id that ended in the middle left.
    let _ = std::fs::remove_dir_all(&hold);
    std::fs::DirBuilder::new().mode(0o700).create(&hold)?;
    let staged = hold.join("s");
    let placed = (|| {
        let listener = UnixListener::bind(&staged)?;
        if access.uid.is_some() || access.gid.is_some() {
            std::os::unix::fs::chown(&staged, access.uid, access.gid)?;
        }
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(access.mode))?;
        std::fs::rename(&staged, path)?;
        Ok(listener)
    })();
    let _ = std::fs::remove_dir_all(&hold);
    placed
}

/// Starts the broker on `listener` and returns this process's own connection
/// to it, the one `ProcessState::init_on_broker` takes.
///
/// That connection is the only one the broker lets become the context
/// manager. The broker's sockets are read and written by `threads` threads
/// (at least one), each connection by one of them. `ended` runs on the first
/// of them whose serving fails; the process cannot serve binder after that.
///
/// # Errors
///
/// Whatever creating the socket pairs or the threads returns.
pub fn start(
    listener: UnixListener,
    threads: usize,
    ended: impl FnOnce(io::Error) + Send + 'static,
) -> io::Result<UnixStream> {
    use rsbinder_broker::server::{peer_credentials, this_process, Server};
    use std::sync::{Arc, Mutex};

    let mut first = Server::new(peer_credentials)?;
    let mut servers = Vec::new();
    for _ in 1..threads {
        servers.push(first.another()?);
    }
    first.listen(listener)?;
    let (mine, theirs) = UnixStream::pair()?;
    first.adopt(theirs, this_process(), true);
    servers.push(first);
    let ended = Arc::new(Mutex::new(Some(ended)));
    for mut server in servers {
        let ended = Arc::clone(&ended);
        std::thread::Builder::new()
            .name("rsb_hub:broker".to_owned())
            .spawn(move || loop {
                if let Err(e) = server.turn(None) {
                    let ended = ended.lock().ok().and_then(|mut ended| ended.take());
                    if let Some(ended) = ended {
                        ended(e);
                    }
                    return;
                }
            })?;
    }
    Ok(mine)
}

/// How many threads [`start`] is given when nothing says: one.
pub const DEFAULT_THREADS: usize = 1;

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("rsb-broker-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// The names in `dir`: the sockets, and nothing `bind` staged them in.
    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn mode_of(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
    }

    #[test]
    fn the_socket_has_the_mode_asked_for() {
        let dir = scratch("mode");
        for mode in [0o600, 0o660, 0o666, 0o400, 0o060] {
            let path = dir.join(format!("s{mode:o}"));
            let access = Access {
                mode,
                ..Access::default()
            };
            let _listener = bind(&path, access).unwrap();
            assert_eq!(mode_of(&path), mode);
        }
        assert_eq!(names(&dir), ["s400", "s60", "s600", "s660", "s666"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_socket_nobody_serves_is_replaced() {
        let dir = scratch("stale");
        let path = dir.join("s");
        drop(bind(&path, Access::default()).unwrap());
        assert!(path.exists(), "a closed listener leaves its path");
        let _listener = bind(&path, Access::default()).unwrap();
        assert!(UnixStream::connect(&path).is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_socket_in_service_is_refused() {
        let dir = scratch("busy");
        let path = dir.join("s");
        let _serving = bind(&path, Access::default()).unwrap();
        let err = bind(&path, Access::default()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AddrInUse);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_file_at_the_path_is_refused_and_kept() {
        let dir = scratch("file");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s");
        std::fs::write(&path, b"kept").unwrap();
        let err = bind(&path, Access::default()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&path).unwrap(), b"kept");
        assert_eq!(names(&dir), ["s"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
