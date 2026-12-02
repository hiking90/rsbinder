// Copyright 2022 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The user-space broker `rsb_hub --socket` runs where there is no binder
//! device (plan 21): the socket it listens on, and the thread that serves it.
//!
//! The socket's mode and owner are the gate a device node's are: a process
//! that cannot connect cannot speak binder to this hub. [`bind`] never leaves
//! the socket open to more than the mode asked for, at any moment: it is
//! bound inside a directory only this process can enter, given its owner and
//! mode there, and moved to its path by `rename(2)`. The process's umask is
//! not touched, so it is safe beside threads that create files.
//!
//! One broker serves a path at a time. What says a broker is serving is a
//! lock (`flock(2)`) on a file beside the socket, which the system lets go
//! of when the process ends: no check of the socket itself tells a broker
//! that ended from one that is slow to accept, and none can be made and
//! acted on in one step.

use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};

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

/// A socket [`bind`] placed, and the lock that keeps another broker off its path.
///
/// The lock goes when this and every thread [`start`] gave it to are gone, or
/// with the process.
#[derive(Debug)]
pub struct Listening {
    /// The socket, listening.
    pub listener: UnixListener,
    lock: File,
}

/// `path` with `suffix` after its last component, in `parent`: `.`-led when `hidden`.
fn beside(parent: &Path, path: &Path, hidden: bool, suffix: &str) -> io::Result<PathBuf> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "the path names no socket"))?;
    let mut beside = OsString::from(if hidden { "." } else { "" });
    beside.push(name);
    beside.push(suffix);
    Ok(parent.join(beside))
}

/// Refuses a `path` that holds something other than a socket.
fn refuse_other_than_a_socket(path: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(found) if found.file_type().is_socket() => Ok(()),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} exists and is not a socket", path.display()),
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Creates what of `parent` is absent, each directory `0755` whatever the umask.
fn make_parent(parent: &Path) -> io::Result<()> {
    use rustix::fs::{fchmod, open, Mode, OFlags};

    let absent = |dir: &&Path| !dir.as_os_str().is_empty() && !dir.exists();
    let absent: Vec<&Path> = parent.ancestors().take_while(absent).collect();
    for dir in absent.into_iter().rev() {
        match std::fs::DirBuilder::new().mode(0o755).create(dir) {
            Ok(()) => {}
            // Made since by another: as it made it.
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
        // `mkdir` takes the umask off its mode, `fchmod` does not; no symlink there is followed.
        let flags = OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let made = open(dir, flags, Mode::empty())?;
        fchmod(&made, Mode::from_raw_mode(0o755))?;
    }
    Ok(())
}

/// Takes the lock of the broker that serves `path`: `lock`, a file beside it that stays.
fn lock_for(path: &Path, lock: &Path) -> io::Result<File> {
    use rustix::fs::{flock, FlockOperation};
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    let named = |kind, what: &str| io::Error::new(kind, format!("{}: {what}", lock.display()));
    // No symlink followed, and no wait on a FIFO put there.
    let flags = libc::O_NOFOLLOW | libc::O_NONBLOCK;
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true);
    let file = match options.mode(0o600).custom_flags(flags).open(lock) {
        Ok(file) => file,
        // A lock that is there and cannot be opened; a directory that cannot be written is below.
        Err(e)
            if e.kind() == io::ErrorKind::PermissionDenied && lock.symlink_metadata().is_ok() =>
        {
            let what = "another user's broker serves the socket or left this lock; \
                        remove it once none runs";
            return Err(named(e.kind(), what));
        }
        Err(e) => return Err(named(e.kind(), &e.to_string())),
    };
    // A hard link to some other file put there would have this process lock that file.
    let found = file.metadata()?;
    if !found.is_file() || found.nlink() != 1 {
        let what = "not a lock file of a broker's; remove it";
        return Err(named(io::ErrorKind::InvalidInput, what));
    }
    // `open` takes the umask off its mode: this user's lock is one its next broker can open.
    let mine = found.uid() == rustix::process::geteuid().as_raw();
    if mine && found.mode() & 0o7777 != 0o600 {
        rustix::fs::fchmod(&file, rustix::fs::Mode::from_raw_mode(0o600))?;
    }
    match flock(&file, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(file),
        Err(rustix::io::Errno::WOULDBLOCK) => Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            format!("a broker is already serving {}", path.display()),
        )),
        Err(e) => Err(named(io::Error::from(e).kind(), &e.to_string())),
    }
}

/// Listens on `path` with `access`, replacing the socket of a broker that ended.
///
/// One broker serves a path at a time: it holds a lock on `<path>.lock`, a
/// file `bind` creates (`0600`) and never removes, for as long as the
/// [`Listening`] returned lives. The system lets go of the lock when the
/// process ends, however it ends, so a socket found at `path` by the holder
/// of the lock is one nobody serves, and is replaced. A listener that does
/// not take the lock is not seen and is replaced too.
///
/// What of the parent directory is absent is created, `0755` whatever the
/// process's umask; a directory that exists is left as it is. The socket is
/// bound in a directory of its own beside `path` (`.<name>.new`, `0700`), so
/// a path seven bytes longer than `path` has to fit a socket address.
///
/// The parent directory is trusted: a user who can write to it can replace
/// the socket, and can hold the lock to keep a broker from starting. After a
/// broker that ran as another user, the lock file is that user's and `bind`
/// fails with `PermissionDenied` until it is removed. In a directory with
/// the sticky bit, replacing another user's socket needs `CAP_FOWNER`.
///
/// # Errors
///
/// `AddrInUse` when a broker is serving `path`, `AlreadyExists` when `path`
/// is something other than a socket (nothing is created then), and whatever
/// the system calls return.
pub fn bind(path: &Path, access: Access) -> io::Result<Listening> {
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let (lock, hold) = (
        beside(parent, path, false, ".lock")?,
        beside(parent, path, true, ".new")?,
    );
    make_parent(parent)?;
    // Before the lock file is made: a path given by mistake gets nothing put beside it.
    refuse_other_than_a_socket(path)?;
    let lock = lock_for(path, &lock)?;
    refuse_other_than_a_socket(path)?;

    // Only the holder of the lock uses it: what is there is of one that ended in the middle.
    let _ = std::fs::remove_dir_all(&hold);
    let made = std::fs::DirBuilder::new().mode(0o700).create(&hold);
    // `mkdir` takes the umask off its mode: the owner's bits are put back for what follows.
    let owners = std::fs::Permissions::from_mode(0o700);
    let made = made.and_then(|()| std::fs::set_permissions(&hold, owners));
    made.map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", hold.display())))?;
    let staged = hold.join("s");
    let placed = (|| -> io::Result<UnixListener> {
        let listener = UnixListener::bind(&staged)?;
        // The mode first, while this process owns it: a chmod after the chown needs `CAP_FOWNER`.
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(access.mode))?;
        if access.uid.is_some() || access.gid.is_some() {
            std::os::unix::fs::chown(&staged, access.uid, access.gid)?;
        }
        // Over the socket of a broker that ended: the path is never without one.
        std::fs::rename(&staged, path)?;
        Ok(listener)
    })();
    let _ = std::fs::remove_dir_all(&hold);
    Ok(Listening {
        listener: placed?,
        lock,
    })
}

/// Starts the broker on what [`bind`] returned and returns this process's own
/// connection to it, the one `ProcessState::init_on_broker` takes.
///
/// That connection is the only one the broker lets become the context
/// manager. The broker's sockets are read and written by `threads` threads
/// (at least one), each connection by one of them. `ended` runs on the first
/// of them whose serving fails; the process cannot serve binder after that.
///
/// # Errors
///
/// Whatever creating the socket pairs or the threads returns. When a thread
/// after the first cannot be created, those already started go on with the
/// lock until the process ends: `bind` on the same path fails with
/// `AddrInUse` in this process from then on.
pub fn start(
    listening: Listening,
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
    first.listen(listening.listener)?;
    let (mine, theirs) = UnixStream::pair()?;
    first.adopt(theirs, this_process(), true);
    servers.push(first);
    let ended = Arc::new(Mutex::new(Some(ended)));
    // Held by every thread: those that go on serve the connections made, with the path theirs.
    let lock = Arc::new(listening.lock);
    for mut server in servers {
        let (ended, lock) = (Arc::clone(&ended), Arc::clone(&lock));
        std::thread::Builder::new()
            .name("rsb_hub:broker".to_owned())
            .spawn(move || loop {
                if let Err(e) = server.turn(None) {
                    let ended = ended.lock().ok().and_then(|mut ended| ended.take());
                    if let Some(ended) = ended {
                        ended(e);
                    }
                    drop(lock);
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

    /// The names in `dir` but the locks: the sockets, and nothing `bind` staged them in.
    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| !name.ends_with(".lock"))
            .collect();
        names.sort();
        names
    }

    /// `bind` once a lock just dropped is free: a child forked meanwhile holds it until `exec`.
    fn bind_again(path: &Path) -> Listening {
        let tried = std::time::Instant::now();
        loop {
            match bind(path, Access::default()) {
                Err(e)
                    if e.kind() == io::ErrorKind::AddrInUse && tried.elapsed().as_secs() < 10 =>
                {
                    std::thread::yield_now();
                }
                bound => return bound.unwrap(),
            }
        }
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
        let _listener = bind_again(&path);
        assert!(UnixStream::connect(&path).is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_socket_in_service_is_refused() {
        let dir = scratch("busy");
        let path = dir.join("s");
        let serving = bind(&path, Access::default()).unwrap();
        // A full backlog, which a connect cannot tell from no listener on some systems.
        serving.listener.set_nonblocking(true).unwrap();
        let err = bind(&path, Access::default()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AddrInUse);
        let _client = UnixStream::connect(&path).unwrap();
        assert!(
            serving.listener.accept().is_ok(),
            "its socket is at the path"
        );
        assert_eq!(mode_of(&dir.join("s.lock")), 0o600);
        // The lock goes with what `bind` returned, and the file stays.
        drop(serving);
        let _next = bind_again(&path);
        assert!(dir.join("s.lock").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A lock file that is a link to some other file is not locked, and the file is kept.
    #[test]
    fn a_lock_that_is_a_link_to_another_file_is_refused() {
        let dir = scratch("link");
        std::fs::create_dir_all(&dir).unwrap();
        let other = dir.join("other");
        std::fs::write(&other, b"kept").unwrap();
        std::fs::hard_link(&other, dir.join("s.lock")).unwrap();
        let err = bind(&dir.join("s"), Access::default()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
        assert_eq!(std::fs::read(&other).unwrap(), b"kept");
        std::fs::remove_file(dir.join("s.lock")).unwrap();
        std::os::unix::fs::symlink(&other, dir.join("s.lock")).unwrap();
        assert!(bind(&dir.join("s"), Access::default()).is_err());
        assert_eq!(names(&dir), ["other"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A directory `bind` makes is `0755` under any umask (in a child: umask is shared).
    #[test]
    fn a_parent_made_for_the_socket_is_0755() {
        const CHILD: &str = "RSB_BROKER_UMASK_CHILD";
        const NAME: &str = "broker::tests::a_parent_made_for_the_socket_is_0755";
        let dir = scratch("umask");
        if let Some(umask) = std::env::var_os(CHILD) {
            let umask = u32::from_str_radix(umask.to_str().unwrap(), 8).unwrap();
            rustix::process::umask(rustix::fs::Mode::from_bits_retain(umask as _));
            let path = dir.join("made").join("s");
            let listener = bind(&path, Access::default()).unwrap();
            assert_eq!(mode_of(&dir), 0o755);
            assert_eq!(mode_of(&dir.join("made")), 0o755);
            // The lock is its user's to open again, as the next broker on the path does.
            assert_eq!(mode_of(&dir.join("made").join("s.lock")), 0o600);
            drop(listener);
            drop(bind_again(&path));
            std::fs::remove_dir_all(&dir).unwrap();
            return;
        }
        for umask in ["0", "77", "277", "377"] {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--test-threads=1"])
                .env(CHILD, umask)
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            // Zero tests run would also exit 0: the filter must have found this test.
            assert!(
                out.status.success() && stdout.contains("1 passed"),
                "umask {umask}: {:?}\n{stdout}\n{}",
                out.status,
                String::from_utf8_lossy(&out.stderr)
            );
        }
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
