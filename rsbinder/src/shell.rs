// Copyright 2026 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Shell commands: the transaction behind Android's `cmd <service> <args>`
//! (`SHELL_COMMAND_TRANSACTION`, AOSP `IBinder::shellCommand`).
//!
//! A caller hands a service a command line and its own stdin, stdout and
//! stderr. The service interprets the arguments inside its own process and
//! answers with an exit code. It gives a service an operator's command line
//! without a method in its AIDL interface.
//!
//! # Service
//!
//! Override [`Interface::shell_command`]:
//!
//! ```no_run
//! # use std::io::Write;
//! # use rsbinder::{Interface, Result};
//! # use rsbinder::shell::ShellCommand;
//! struct Service;
//!
//! impl Interface for Service {
//!     fn shell_command(&self, cmd: &ShellCommand) -> Result<i32> {
//!         match cmd.args().first().map(String::as_str) {
//!             Some("status") => {
//!                 writeln!(cmd.stdout(), "ok")?;
//!                 Ok(0)
//!             }
//!             _ => {
//!                 writeln!(cmd.stderr(), "usage: status")?;
//!                 Ok(1)
//!             }
//!         }
//!     }
//! }
//! ```
//!
//! rsbinder refuses a caller before the handler runs unless its uid is one
//! of:
//!
//! | Target | Allowed uid |
//! | --- | --- |
//! | Android | `0`, and `2000` (`AID_SHELL`), as the NDK and Java's `Binder` do |
//! | elsewhere | `0`, and the effective uid of the service's process |
//!
//! Elsewhere than on Android, a command the service's own process runs on
//! its own binder, from a thread that is not handling a transaction, is not
//! checked: that caller's uid is the process's real uid, which differs from
//! the effective one in a set-uid process.
//!
//! The handler narrows that further with
//! [`ShellCommand::calling_uid`]; nothing widens it. Over RPC a transport
//! that carries no uid (TCP, vsock, TLS) is refused, and so is a session
//! that cannot carry file descriptors.
//!
//! The handler runs on the binder thread that received the transaction and
//! holds it until it returns: a command that waits on stdin keeps one thread
//! of the pool for as long. The handler runs with the service's privileges
//! on a command line the caller chose. A caller that exits (Ctrl-C) does not
//! stop the handler, which keeps its copies of the three descriptors.
//!
//! # Caller
//!
//! [`run`] sends the command and waits for the exit code; `rsb_service cmd`
//! is a command line around it. [`RemoteProxy::shell_command`](crate::RemoteProxy::shell_command)
//! is the transaction alone.
//!
//! # Differences from AOSP
//!
//! - The default handler writes `No shell command implementation.` to
//!   stderr and answers `INVALID_OPERATION`. C++ `BBinder` answers that
//!   status without the text, AOSP's Rust backend answers success, and
//!   Java writes the text and answers `0`.
//! - A handler's `Err` reaches the caller through the result receiver only,
//!   as in C++ and Java; the transaction itself succeeds. The NDK also
//!   fails the transaction, which makes `cmd` print `Failure calling
//!   service` after the handler's own output.
//! - The three descriptors are closed before the result is sent, so a
//!   caller that reads a pipe to end-of-file is not kept waiting by the
//!   service once it has the result. AOSP closes them after.
//! - [`run`] ends when the service dies. AOSP `cmd` waits for a result
//!   without bound.

use std::fs::File;
use std::os::fd::{BorrowedFd, OwnedFd};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use crate::binder::{
    DeathRecipient, FromIBinder, Interface, SIBinder, Strong, Transport, WIBinder,
    SHELL_COMMAND_TRANSACTION,
};
use crate::error::{Result, StatusCode};
use crate::parcel::Parcel;
use crate::status::BinderResult;
use crate::sys::binder::{pid_t, uid_t};
use crate::ParcelFileDescriptor;

// Private: nothing outside this module names the two interfaces.
mod generated {
    include!(concat!(env!("OUT_DIR"), "/shell.rs"));
}

use generated::com::android::internal::os::IResultReceiver::{BnResultReceiver, IResultReceiver};
use generated::com::android::internal::os::IShellCallback::{BnShellCallback, IShellCallback};

/// AOSP `AID_SHELL` (`system/core/libcutils/include/private/android_filesystem_config.h`).
#[cfg(target_os = "android")]
const AID_SHELL: uid_t = 2000;

/// What a receiver is sent when no result was decided: Java's value for a handler that threw.
const NO_RESULT: i32 = -1;

/// One shell command, as a service's handler sees it: the command line, the
/// caller's three descriptors, and the caller.
///
/// [`Interface::shell_command`] borrows it
/// for the length of the call. rsbinder closes the descriptors when the
/// handler returns, before it sends the result, so a handler that needs one
/// longer duplicates it ([`File::try_clone`]).
#[derive(Debug)]
pub struct ShellCommand {
    args: Vec<String>,
    stdin: File,
    stdout: File,
    stderr: File,
    callback: Option<SIBinder>,
    uid: uid_t,
    pid: pid_t,
}

impl ShellCommand {
    /// The command line, without the service's name: for `cmd foo list -a`,
    /// `["list", "-a"]`.
    pub fn args(&self) -> &[String] {
        &self.args
    }

    /// The caller's stdin. `&File` implements [`Read`](std::io::Read), so
    /// `cmd.stdin().read_to_string(&mut s)` reads it.
    ///
    /// A read waits for the caller's input on the binder thread.
    pub fn stdin(&self) -> &File {
        &self.stdin
    }

    /// The caller's stdout. `&File` implements [`Write`](std::io::Write), so
    /// `writeln!(cmd.stdout(), ..)` writes to it.
    pub fn stdout(&self) -> &File {
        &self.stdout
    }

    /// The caller's stderr; see [`stdout`](Self::stdout).
    pub fn stderr(&self) -> &File {
        &self.stderr
    }

    /// The uid of the caller, as it was when the transaction arrived. It
    /// stays the same after the handler makes binder calls of its own, which
    /// [`get_calling_uid`](crate::thread_state::get_calling_uid) does not
    /// promise on a thread that has since handled a nested transaction.
    pub fn calling_uid(&self) -> uid_t {
        self.uid
    }

    /// The pid of the caller; see [`calling_uid`](Self::calling_uid). `-1`
    /// over an RPC transport that names no pid.
    pub fn calling_pid(&self) -> pid_t {
        self.pid
    }

    /// Ask the caller to open `path` and hand back the descriptor (AOSP
    /// `IShellCallback.openFile`). The caller opens it with its own
    /// privileges, relative to its own working directory, so a command can
    /// read or write a file the operator names without the service being
    /// able to reach it.
    ///
    /// `mode` is one of `"r"`, `"r+"`, `"w"` (create and truncate) and
    /// `"w+"`.
    ///
    /// On Android the request carries this process's SELinux context
    /// (`/proc/self/attr/current`), which `cmd` checks against the file's
    /// label; an empty context makes `cmd` skip that check, so a context
    /// that cannot be read is sent as it is, empty. Elsewhere the context is
    /// empty.
    ///
    /// # Errors
    ///
    /// [`StatusCode::InvalidOperation`] when the caller passed no callback,
    /// as [`run`] does unless given a [`FileOpener`].
    /// [`StatusCode::PermissionDenied`] when the caller refused: the file
    /// could not be opened, the mode is not one of the four, the caller's
    /// policy forbids it, or the command is no longer running. The reply
    /// carries no reason; the caller reports it on its own side. Otherwise
    /// the status of the failed call.
    pub fn open_file(&self, path: &str, mode: &str) -> Result<OwnedFd> {
        let callback = self.callback.clone().ok_or(StatusCode::InvalidOperation)?;
        let callback: Strong<dyn IShellCallback> = FromIBinder::try_from(callback)?;
        callback
            .r#openFile(path, &own_selinux_context(), mode)
            .map_err(StatusCode::from)?
            .map(OwnedFd::from)
            .ok_or(StatusCode::PermissionDenied)
    }
}

/// This process's SELinux context on Android, `""` when unreadable and elsewhere.
fn own_selinux_context() -> String {
    #[cfg(target_os = "android")]
    {
        let raw = std::fs::read("/proc/self/attr/current").unwrap_or_default();
        String::from_utf8_lossy(&raw)
            .trim_end_matches(['\0', '\n'])
            .to_owned()
    }
    #[cfg(not(target_os = "android"))]
    String::new()
}

/// The default of `Interface::shell_command` and `Remotable::on_shell_command`.
pub(crate) fn not_implemented(cmd: &ShellCommand) -> Result<i32> {
    use std::io::Write;

    // Java `Binder.handleShellCommand`'s text; `cmd` prints nothing for a bare status.
    let _ = writeln!(cmd.stderr(), "No shell command implementation.");
    Err(StatusCode::InvalidOperation)
}

/// Whether `uid` may run a shell command in this process (module doc "Service").
fn caller_allowed(uid: uid_t) -> bool {
    #[cfg(target_os = "android")]
    let peer = AID_SHELL;
    #[cfg(not(target_os = "android"))]
    let peer = rustix::process::geteuid().as_raw();
    uid == 0 || uid == peer
}

/// A call this process makes on itself, outside any transaction; it carries the real uid.
fn own_call() -> bool {
    // Android keeps AOSP's rule, which checks `getCallingUid()` for a local call too.
    cfg!(not(target_os = "android")) && !crate::thread_state::is_handling_transaction()
}

/// Sends the result exactly once: what `send` is given, or [`NO_RESULT`] when dropped unsent.
struct ResultGuard {
    receiver: Option<SIBinder>,
}

impl ResultGuard {
    fn send(&mut self, code: i32) {
        let Some(receiver) = self.receiver.take() else {
            return;
        };
        let sent = <dyn IResultReceiver as FromIBinder>::try_from(receiver)
            .and_then(|receiver| receiver.r#send(code).map_err(StatusCode::from));
        if let Err(e) = sent {
            log::debug!("shell command: the result {code} was not delivered: {e:?}");
        }
    }
}

impl Drop for ResultGuard {
    fn drop(&mut self) {
        // An early return or a handler's panic: AOSP `cmd` waits for a result without bound.
        self.send(NO_RESULT);
    }
}

/// AOSP `BBinder::onTransact`'s loop: stops at the end of the data, allocates per string read.
fn read_args(reader: &mut Parcel) -> Vec<String> {
    let argc = reader.read::<i32>().unwrap_or(0);
    let mut args = Vec::new();
    for _ in 0..argc.max(0) {
        // Not left to the read: one at the end of the data does not fail, and `argc` is the peer's.
        if reader.data_avail() == 0 {
            break;
        }
        // AOSP `readString16()` reads a null string as empty.
        match reader.read::<Option<String>>() {
            Ok(arg) => args.push(arg.unwrap_or_default()),
            Err(_) => break,
        }
    }
    args
}

/// The service side of `SHELL_COMMAND_TRANSACTION`, kernel and RPC: read, check, run, answer.
pub(crate) fn dispatch(
    reader: &mut Parcel,
    handler: impl FnOnce(&ShellCommand) -> Result<i32>,
) -> Result<()> {
    // Read to the end before refusing anything: the receiver a refusal goes to is last.
    let fds = [reader.read_fd(), reader.read_fd(), reader.read_fd()];
    let args = read_args(reader);
    let callback = reader.read::<Option<SIBinder>>().ok().flatten();
    let receiver = reader.read::<Option<SIBinder>>().ok().flatten();
    let has_receiver = receiver.is_some();
    // Declared before the command, so an unwind closes the descriptors and then sends.
    let mut result = ResultGuard { receiver };

    let uid = crate::thread_state::get_calling_uid();
    let pid = crate::thread_state::get_calling_pid();
    if !own_call() && !caller_allowed(uid) {
        log::warn!("shell command from uid {uid} (pid {pid}) refused");
        return Err(StatusCode::PermissionDenied);
    }
    let [Ok(stdin), Ok(stdout), Ok(stderr)] = fds else {
        log::warn!("shell command without three file descriptors refused");
        return Err(StatusCode::BadValue);
    };

    let cmd = ShellCommand {
        args,
        stdin: stdin.into(),
        stdout: stdout.into(),
        stderr: stderr.into(),
        callback,
        uid,
        pid,
    };
    let outcome = handler(&cmd);
    // Both copies close before the result is sent (module doc "Differences from AOSP").
    drop(cmd);
    reader.close_fds();
    match outcome {
        Ok(code) => result.send(code),
        Err(status) if has_receiver => result.send(status.into()),
        // No receiver: the transaction status is the only way out.
        Err(status) => return Err(status),
    }
    Ok(())
}

/// The request body of AOSP `IBinder::shellCommand`; the parcel duplicates the descriptors.
pub(crate) fn write_request(
    data: &mut Parcel,
    io: Stdio<'_>,
    args: &[String],
    callback: Option<&SIBinder>,
    result: Option<&SIBinder>,
) -> Result<()> {
    data.write_fd(io.stdin)?;
    data.write_fd(io.stdout)?;
    data.write_fd(io.stderr)?;
    let argc = i32::try_from(args.len()).map_err(|_| StatusCode::BadValue)?;
    data.write::<i32>(&argc)?;
    for arg in args {
        data.write(arg)?;
    }
    data.write(&callback.cloned())?;
    data.write(&result.cloned())
}

/// The three descriptors a shell command is given.
///
/// They are borrowed: the request duplicates them, and the service's copies
/// close when its handler returns.
#[derive(Debug, Clone, Copy)]
pub struct Stdio<'a> {
    /// What the handler reads as its stdin.
    pub stdin: BorrowedFd<'a>,
    /// What the handler writes as its stdout.
    pub stdout: BorrowedFd<'a>,
    /// What the handler writes as its stderr.
    pub stderr: BorrowedFd<'a>,
}

impl Stdio<'static> {
    /// This process's own stdin, stdout and stderr, as AOSP `cmd` passes.
    pub fn inherit() -> Self {
        Stdio {
            stdin: rustix::stdio::stdin(),
            stdout: rustix::stdio::stdout(),
            stderr: rustix::stdio::stderr(),
        }
    }
}

#[derive(Default)]
struct Slot {
    code: Option<i32>,
    dead: bool,
}

/// What a waiting caller is woken by: the result, or the service's death.
#[derive(Default)]
struct Waiter {
    slot: Mutex<Slot>,
    changed: Condvar,
}

impl Waiter {
    fn slot(&self) -> MutexGuard<'_, Slot> {
        self.slot.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The result, or `DeadObject` once the service died without one.
    fn wait(&self) -> Result<i32> {
        let mut slot = self.slot();
        loop {
            // The result first: a service may send it and exit at once.
            if let Some(code) = slot.code {
                return Ok(code);
            }
            if slot.dead {
                return Err(StatusCode::DeadObject);
            }
            slot = self
                .changed
                .wait(slot)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

impl DeathRecipient for Waiter {
    fn binder_died(&self, _who: &WIBinder) {
        self.slot().dead = true;
        self.changed.notify_all();
    }
}

struct Receiver(Arc<Waiter>);

impl Interface for Receiver {}

impl IResultReceiver for Receiver {
    fn r#send(&self, code: i32) -> BinderResult<()> {
        self.0.slot().code = Some(code);
        self.0.changed.notify_all();
        Ok(())
    }
}

/// Why a [`FileOpener`] did not open a file a service asked for.
#[derive(Debug)]
#[non_exhaustive]
pub enum OpenRefusal {
    /// The request came from a uid other than this process's effective uid,
    /// and the opener was made with [`FileOpener::same_uid`].
    OtherUid(uid_t),
    /// The request came while no command was running: before [`run`] sent
    /// the command or after the handler returned.
    NotRunning,
    /// The mode is none of `"r"`, `"r+"`, `"w"` and `"w+"`.
    InvalidMode(String),
    /// `open(2)` failed.
    Io(std::io::Error),
}

impl std::fmt::Display for OpenRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OpenRefusal::OtherUid(uid) => write!(f, "the service runs as another uid ({uid})"),
            OpenRefusal::NotRunning => f.write_str("no command is running"),
            OpenRefusal::InvalidMode(mode) => write!(f, "invalid mode {mode:?}"),
            OpenRefusal::Io(e) => e.fmt(f),
        }
    }
}

/// Whether an opener answers a service of uid `caller`; `own` is this process's effective uid.
fn opener_answers(any_uid: bool, caller: uid_t, own: uid_t) -> bool {
    any_uid || caller == own
}

type RefusalHook = Arc<dyn Fn(&str, &OpenRefusal) + Send + Sync>;

struct OpenerState {
    any_uid: bool,
    /// The commands being run with this opener; a request outside one is refused.
    running: AtomicUsize,
    on_refusal: Mutex<Option<RefusalHook>>,
}

impl OpenerState {
    fn open(&self, path: &str, mode: &str) -> std::result::Result<OwnedFd, OpenRefusal> {
        use std::os::unix::fs::OpenOptionsExt;

        if self.running.load(Ordering::Acquire) == 0 {
            return Err(OpenRefusal::NotRunning);
        }
        let uid = crate::thread_state::get_calling_uid();
        let own = rustix::process::geteuid().as_raw();
        if !own_call() && !opener_answers(self.any_uid, uid, own) {
            return Err(OpenRefusal::OtherUid(uid));
        }
        let mut options = std::fs::OpenOptions::new();
        // AOSP `cmd`'s four modes and its creation mode.
        match mode {
            "r" => options.read(true),
            "r+" => options.read(true).write(true),
            "w" => options.write(true).create(true).truncate(true),
            "w+" => options.read(true).write(true).create(true).truncate(true),
            other => return Err(OpenRefusal::InvalidMode(other.to_owned())),
        };
        options
            .mode(0o770)
            .open(path)
            .map(OwnedFd::from)
            .map_err(OpenRefusal::Io)
    }
}

struct Callback(Arc<OpenerState>);

impl Interface for Callback {}

impl IShellCallback for Callback {
    fn r#openFile(
        &self,
        path: &str,
        _context: &str,
        mode: &str,
    ) -> BinderResult<Option<ParcelFileDescriptor>> {
        match self.0.open(path, mode) {
            Ok(fd) => Ok(Some(ParcelFileDescriptor::new(fd))),
            Err(why) => {
                let hook = self
                    .0
                    .on_refusal
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone();
                // Outside the lock: the hook is the caller's code.
                if let Some(hook) = hook {
                    hook(path, &why);
                }
                // AOSP `BnShellCallback`: a refusal is a null descriptor, not an error.
                Ok(None)
            }
        }
    }
}

/// Counts one running command on an opener for as long as it lives.
struct Running<'a>(&'a OpenerState);

impl<'a> Running<'a> {
    fn enter(state: &'a OpenerState) -> Self {
        state.running.fetch_add(1, Ordering::AcqRel);
        Running(state)
    }
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.running.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Opens the files a service asks for through
/// [`ShellCommand::open_file`], on the caller's side of a shell command and
/// with the caller's privileges (the `IShellCallback` AOSP `cmd` passes).
///
/// A file is opened relative to this process's working directory; an
/// absolute path is opened as it is. `"w"` and `"w+"` create the file with
/// mode `0770` (less the umask) and truncate it. A request is answered only
/// while [`run`] is waiting for the handler, as `cmd` does.
///
/// # Which service may ask
///
/// The opener opens whatever path the service names, so it lends the
/// service this process's access to the file system. AOSP `cmd` bounds that
/// with an SELinux check of the service's domain against the file's label.
/// rsbinder bounds it by uid:
///
/// - [`same_uid`](Self::same_uid) answers a service whose uid equals this
///   process's effective uid. That service could have opened the file
///   itself, so nothing is lent.
/// - [`any_uid`](Self::any_uid) answers every service. Run as root against
///   a service of another uid, it lets that service read any file root can
///   read, and create or truncate any file root can write.
pub struct FileOpener {
    state: Arc<OpenerState>,
    binder: SIBinder,
}

impl FileOpener {
    fn new(any_uid: bool) -> Self {
        let state = Arc::new(OpenerState {
            any_uid,
            running: AtomicUsize::new(0),
            on_refusal: Mutex::new(None),
        });
        let binder = BnShellCallback::new_binder(Callback(Arc::clone(&state))).as_binder();
        FileOpener { state, binder }
    }

    /// An opener that answers a service running as this process's effective
    /// uid and refuses every other ([`OpenRefusal::OtherUid`]).
    pub fn same_uid() -> Self {
        Self::new(false)
    }

    /// An opener that answers a service of any uid; see "Which service may
    /// ask" on the type.
    pub fn any_uid() -> Self {
        Self::new(true)
    }

    /// Call `hook` with the path and the reason each time a request is
    /// refused. The service is told only that the file was not opened, so
    /// this is where the operator learns why. The hook runs on a binder
    /// thread, while [`run`] waits.
    pub fn on_refusal(self, hook: impl Fn(&str, &OpenRefusal) + Send + Sync + 'static) -> Self {
        *self
            .state
            .on_refusal
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(hook));
        self
    }
}

impl std::fmt::Debug for FileOpener {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileOpener")
            .field("any_uid", &self.state.any_uid)
            .finish_non_exhaustive()
    }
}

/// Run a shell command on `binder` and wait for its exit code: what AOSP
/// `cmd <service> <args>` does once it has the service.
///
/// The handler on the other side is
/// [`Interface::shell_command`], or the
/// `onShellCommand` of a Java, C++ or NDK service. It reads and writes `io`
/// directly while this call waits.
///
/// With `opener`, the service may ask this process to open files for it
/// ([`ShellCommand::open_file`]); without one the request carries no
/// callback and such a command fails on the service's side.
///
/// The result arrives as a oneway call back into this process, so `run`
/// starts the binder thread pool if the process has kernel binder and has
/// not started it.
///
/// # Errors
///
/// The status of the transaction when it fails:
/// [`StatusCode::PermissionDenied`] when the service refuses this caller,
/// [`StatusCode::DeadObject`] when the service dies while its handler runs,
/// [`StatusCode::FdsNotAllowed`] over an RPC session that carries no file
/// descriptors. [`StatusCode::DeadObject`] also when the service dies after
/// the transaction returned and before a result arrived.
/// [`StatusCode::InvalidOperation`], before anything is sent, over an RPC
/// session the service cannot call back on
/// ([`TransportCaps::CALLBACKS`](crate::TransportCaps::CALLBACKS)): the
/// result would have no way to arrive.
///
/// A result that is the service's own failure is `Ok`: a handler's `Err`
/// arrives as that status's negative number, and a service without a
/// handler answers `-38` (`INVALID_OPERATION`).
///
/// # Waiting
///
/// There is no timeout. A service that is alive and does not answer keeps
/// this call waiting; a kernel binder call cannot be abandoned, so a
/// deadline here would leave the calling thread in the transaction anyway.
/// A caller that needs a bound runs the command in a process it can end.
///
/// A service that sends its result and exits at once queues the result
/// before its death notification. A process that reads binder work on one
/// thread sees them in that order and returns the result. With more pool
/// threads the death notification can be handled first, and `run` then
/// returns [`StatusCode::DeadObject`] for a command that did finish.
///
/// Over RPC the death of the service is seen only where
/// [`IBinder::link_to_death`](crate::IBinder::link_to_death) is supported
/// on the session; elsewhere `run` waits for the result alone. A reply
/// timeout set on the session (`RpcSession::set_reply_timeout`) counts the
/// handler's whole run as one unanswered call, and ends the session when
/// the handler takes longer.
pub fn run(
    binder: &SIBinder,
    args: &[String],
    io: Stdio<'_>,
    opener: Option<&FileOpener>,
) -> Result<i32> {
    if crate::ProcessState::is_initialized() {
        crate::ProcessState::start_thread_pool();
    }
    let transport = binder.__transport().ok_or(StatusCode::BadType)?;
    let waiter = Arc::new(Waiter::default());
    let receiver = BnResultReceiver::new_binder(Receiver(Arc::clone(&waiter))).as_binder();

    let _link = match transport {
        Transport::Remote(_) => {
            let recipient: Arc<dyn DeathRecipient> = waiter.clone();
            match crate::DeathLink::new(binder, recipient) {
                Ok(link) => Some(link),
                // A session that cannot watch its peer: the result is all there is to wait for.
                Err(StatusCode::InvalidOperation) => None,
                Err(e) => return Err(e),
            }
        }
        Transport::Local(_) => None,
    };

    let mut data = match transport {
        Transport::Remote(remote) => remote.prepare_transact(false)?,
        Transport::Local(_) => {
            crate::native::__local_transport_ready()?;
            Parcel::new()
        }
    };
    write_request(
        &mut data,
        io,
        args,
        opener.map(|o| &o.binder),
        Some(&receiver),
    )?;
    if let Transport::Remote(_) = transport {
        // The result is a call into this process: without a way back it would never arrive.
        crate::TransportCaps::__of_binder(binder)
            .require(crate::TransportCaps::CALLBACKS, "shell::run")?;
    }
    {
        // AOSP `cmd` clears `mActive` when `transact` returns.
        let _running = opener.map(|o| Running::enter(&o.state));
        transport.submit_transact(SHELL_COMMAND_TRANSACTION, data, 0)?;
    }
    waiter.wait()
}

#[cfg(all(test, any(target_os = "linux", target_os = "android")))]
mod tests {
    use std::io::{Read, Write};
    use std::os::fd::AsFd;

    use super::*;
    use crate::binder::{Remotable, TransactionCode};
    use crate::{Binder, ProcessState};

    type Handler = Box<dyn Fn(&ShellCommand) -> Result<i32> + Send + Sync>;

    /// A binder whose shell handler is the closure; `None` keeps the trait's default.
    struct Svc(Option<Handler>);

    impl Remotable for Svc {
        fn descriptor() -> &'static str {
            "rsbinder.test.IShell"
        }
        fn on_transact(&self, _: TransactionCode, _: &mut Parcel, _: &mut Parcel) -> Result<()> {
            Err(StatusCode::UnknownTransaction)
        }
        fn on_dump(&self, _: &mut dyn Write, _: &[String]) -> Result<()> {
            Ok(())
        }
        fn on_shell_command(&self, cmd: &ShellCommand) -> Result<i32> {
            match &self.0 {
                Some(handler) => handler(cmd),
                None => not_implemented(cmd),
            }
        }
    }

    fn service(handler: impl Fn(&ShellCommand) -> Result<i32> + Send + Sync + 'static) -> SIBinder {
        ProcessState::init_default().expect("init_default");
        Interface::as_binder(&Binder::new(Svc(Some(Box::new(handler)))))
    }

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    /// Three pipes for one command: what stdin holds is written up front.
    struct Pipes {
        stdin: OwnedFd,
        stdout: (OwnedFd, Option<OwnedFd>),
        stderr: (OwnedFd, Option<OwnedFd>),
    }

    impl Pipes {
        fn new(input: &[u8]) -> Self {
            let (stdin, feed) = rustix::pipe::pipe().unwrap();
            File::from(feed).write_all(input).unwrap();
            let (out_r, out_w) = rustix::pipe::pipe().unwrap();
            let (err_r, err_w) = rustix::pipe::pipe().unwrap();
            Pipes {
                stdin,
                stdout: (out_r, Some(out_w)),
                stderr: (err_r, Some(err_w)),
            }
        }

        fn io(&self) -> Stdio<'_> {
            Stdio {
                stdin: self.stdin.as_fd(),
                stdout: self.stdout.1.as_ref().unwrap().as_fd(),
                stderr: self.stderr.1.as_ref().unwrap().as_fd(),
            }
        }

        /// Reads both to end-of-file, which comes only once no copy of a write end is open.
        fn output(mut self) -> (String, String) {
            self.stdout.1 = None;
            self.stderr.1 = None;
            let read = |fd: OwnedFd| {
                let mut text = String::new();
                File::from(fd).read_to_string(&mut text).unwrap();
                text
            };
            (read(self.stdout.0), read(self.stderr.0))
        }
    }

    /// A result receiver made by hand, for a request `run` does not build.
    fn receiver() -> (Arc<Waiter>, SIBinder) {
        let waiter = Arc::new(Waiter::default());
        let binder = BnResultReceiver::new_binder(Receiver(Arc::clone(&waiter))).as_binder();
        (waiter, binder)
    }

    fn transact(binder: &SIBinder, mut data: Parcel) -> Result<()> {
        let mut reply = Parcel::new();
        binder
            .as_transactable()
            .unwrap()
            .transact(SHELL_COMMAND_TRANSACTION, &mut data, &mut reply)
    }

    /// AC-24.1, AC-24.3, AC-24.7: the handler gets the command line and the three descriptors.
    #[test]
    #[serial_test::serial(binder)]
    fn a_handler_reads_stdin_writes_both_outputs_and_picks_the_code() {
        let binder = service(|cmd| {
            let mut input = String::new();
            cmd.stdin().read_to_string(&mut input)?;
            write!(cmd.stdout(), "{}|{input}", cmd.args().join(","))?;
            write!(cmd.stderr(), "uid={}", cmd.calling_uid())?;
            Ok(7)
        });
        let pipes = Pipes::new(b"typed");
        let code = run(&binder, &args(&["list", "-a", ""]), pipes.io(), None);
        assert_eq!(code, Ok(7));
        let (out, err) = pipes.output();
        assert_eq!(out, "list,-a,|typed");
        assert_eq!(err, format!("uid={}", rustix::process::getuid().as_raw()));
    }

    /// AC-24.2: a service without a handler says so and answers `INVALID_OPERATION`.
    #[test]
    #[serial_test::serial(binder)]
    fn the_default_handler_writes_its_notice_and_answers_invalid_operation() {
        ProcessState::init_default().expect("init_default");
        let binder = Interface::as_binder(&Binder::new(Svc(None)));
        let pipes = Pipes::new(b"");
        let code = run(&binder, &[], pipes.io(), None);
        assert_eq!(code, Ok(i32::from(StatusCode::InvalidOperation)));
        let (out, err) = pipes.output();
        assert_eq!(out, "");
        assert_eq!(err, "No shell command implementation.\n");
    }

    /// AC-24.3: a handler's `Err` goes to the receiver; without one it is the transaction's.
    #[test]
    #[serial_test::serial(binder)]
    fn a_handler_error_is_the_result_and_fails_the_call_only_without_a_receiver() {
        let binder = service(|_| Err(StatusCode::NameNotFound));
        let pipes = Pipes::new(b"");
        assert_eq!(
            run(&binder, &[], pipes.io(), None),
            Ok(i32::from(StatusCode::NameNotFound))
        );

        let mut data = Parcel::new();
        write_request(&mut data, pipes.io(), &[], None, None).unwrap();
        assert_eq!(transact(&binder, data), Err(StatusCode::NameNotFound));
    }

    /// AC-24.15: a handler that panics still answers, with `-1`.
    #[test]
    #[serial_test::serial(binder)]
    fn a_handler_that_panics_sends_minus_one() {
        let binder = service(|_| panic!("handler panic (expected by this test)"));
        let pipes = Pipes::new(b"");
        let (waiter, result) = receiver();
        let mut data = Parcel::new();
        write_request(&mut data, pipes.io(), &[], None, Some(&result)).unwrap();
        let unwound =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| transact(&binder, data)));
        assert!(unwound.is_err());
        assert_eq!(waiter.slot().code, Some(NO_RESULT));
        // The descriptors went with the unwind too.
        assert_eq!(pipes.output(), (String::new(), String::new()));
    }

    /// AC-24.5: a request whose descriptors cannot be read is refused before the handler.
    #[test]
    #[serial_test::serial(binder)]
    fn a_request_without_three_descriptors_is_refused() {
        let binder = service(|_| panic!("the handler must not run"));
        let pipes = Pipes::new(b"");
        let (_waiter, result) = receiver();
        // A binder object where stdin belongs.
        let mut data = Parcel::new();
        data.write(&Some(result)).unwrap();
        data.write_fd(pipes.io().stdout).unwrap();
        data.write_fd(pipes.io().stderr).unwrap();
        assert_eq!(transact(&binder, data), Err(StatusCode::BadValue));

        let mut data = Parcel::new();
        data.write::<i32>(&7).unwrap();
        assert_eq!(transact(&binder, data), Err(StatusCode::BadValue));
    }

    /// The guard sends once: what `send` was given, or `-1` when dropped unsent.
    #[test]
    fn a_guard_dropped_unsent_sends_minus_one_once() {
        let (waiter, result) = receiver();
        let mut guard = ResultGuard {
            receiver: Some(result),
        };
        guard.send(3);
        drop(guard);
        assert_eq!(waiter.slot().code, Some(3));

        let (waiter, result) = receiver();
        drop(ResultGuard {
            receiver: Some(result),
        });
        assert_eq!(waiter.slot().code, Some(NO_RESULT));
    }

    /// Records, when the result arrives, whether the read end of the stdout pipe has hung up.
    struct AtResult {
        out: OwnedFd,
        hung_up: Arc<Mutex<Option<bool>>>,
    }

    impl Interface for AtResult {}

    impl IResultReceiver for AtResult {
        fn r#send(&self, _code: i32) -> BinderResult<()> {
            use rustix::event::{poll, PollFd, PollFlags, Timespec};

            let mut fds = [PollFd::new(&self.out, PollFlags::IN)];
            let now = Timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            poll(&mut fds, Some(&now)).unwrap();
            *self.hung_up.lock().unwrap() = Some(fds[0].revents().contains(PollFlags::HUP));
            Ok(())
        }
    }

    /// The service holds no copy of a descriptor once the result is sent: the request's go too.
    #[test]
    #[serial_test::serial(binder)]
    fn the_descriptors_are_closed_when_the_result_arrives() {
        let binder = service(|_| Ok(0));
        let mut pipes = Pipes::new(b"");
        let hung_up = Arc::new(Mutex::new(None));
        let at_result = AtResult {
            out: pipes.stdout.0.try_clone().unwrap(),
            hung_up: Arc::clone(&hung_up),
        };
        let result = BnResultReceiver::new_binder(at_result).as_binder();
        let mut data = Parcel::new();
        write_request(&mut data, pipes.io(), &[], None, Some(&result)).unwrap();
        // Only the request's copies of the write ends are left.
        pipes.stdout.1 = None;
        pipes.stderr.1 = None;
        transact(&binder, data).unwrap();
        assert_eq!(*hung_up.lock().unwrap(), Some(true));
    }

    /// A thread outside any transaction calls as the process itself, which is not uid-checked.
    #[test]
    #[cfg(not(target_os = "android"))]
    fn a_call_outside_a_transaction_is_the_process_own() {
        assert!(own_call());
    }

    /// AC-24.6: `argc` is a bound, not a count to allocate; a null string is empty.
    #[test]
    #[serial_test::serial(binder)]
    fn args_stop_at_the_end_of_the_data() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&seen);
        let binder = service(move |cmd| {
            record.lock().unwrap().push(cmd.args().to_vec());
            Ok(0)
        });
        let pipes = Pipes::new(b"");
        let request = |argc: i32, strings: &[Option<&str>]| {
            let mut data = Parcel::new();
            let io = pipes.io();
            data.write_fd(io.stdin).unwrap();
            data.write_fd(io.stdout).unwrap();
            data.write_fd(io.stderr).unwrap();
            data.write::<i32>(&argc).unwrap();
            for s in strings {
                data.write(&s.map(str::to_owned)).unwrap();
            }
            data
        };
        // No callback and no receiver follow: both read as absent.
        transact(&binder, request(1000, &[Some("only")])).unwrap();
        transact(&binder, request(-3, &[])).unwrap();
        transact(&binder, request(2, &[None, Some("b")])).unwrap();
        assert_eq!(
            *seen.lock().unwrap(),
            [args(&["only"]), args(&[]), args(&["", "b"])]
        );
    }

    /// The allowed callers elsewhere than on Android: root and this process's effective uid.
    #[test]
    #[cfg(not(target_os = "android"))]
    fn only_root_and_the_own_uid_may_call() {
        let own = rustix::process::geteuid().as_raw();
        assert!(caller_allowed(0));
        assert!(caller_allowed(own));
        assert!(!caller_allowed(own.max(1) + 1));
        // The fail-closed uid of an RPC transport that names none.
        assert!(!caller_allowed(u32::MAX));
    }

    #[test]
    fn an_opener_answers_another_uid_only_when_made_for_any() {
        assert!(opener_answers(false, 1000, 1000));
        assert!(!opener_answers(false, 1001, 1000));
        assert!(!opener_answers(false, 1000, 0));
        assert!(opener_answers(true, 1001, 1000));
    }

    /// A file of this test in the temp directory, removed when dropped.
    struct TempFile(std::path::PathBuf);

    impl TempFile {
        fn new(tag: &str) -> Self {
            let name = format!("rsbinder-shell-{}-{tag}", std::process::id());
            TempFile(std::env::temp_dir().join(name))
        }
        fn path(&self) -> String {
            self.0.to_str().unwrap().to_owned()
        }
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    /// AC-24.8: the caller opens what the handler names, in the four modes, while it runs.
    #[test]
    #[serial_test::serial(binder)]
    fn a_handler_opens_files_through_the_caller() {
        let file = TempFile::new("open");
        let binder = service(|cmd| {
            let path = &cmd.args()[0];
            File::from(cmd.open_file(path, "w")?).write_all(b"first")?;
            let mut both = File::from(cmd.open_file(path, "r+")?);
            let mut text = String::new();
            both.read_to_string(&mut text)?;
            both.write_all(b"+more")?;
            File::from(cmd.open_file(path, "r")?).read_to_string(&mut text)?;
            // `w+` truncates what the three before it left.
            File::from(cmd.open_file(path, "w+")?).read_to_string(&mut text)?;
            write!(cmd.stdout(), "{text}")?;
            Ok(match cmd.open_file(path, "a") {
                Err(StatusCode::PermissionDenied) => 0,
                _ => 1,
            })
        });
        let refused = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&refused);
        let opener = FileOpener::same_uid().on_refusal(move |path, why| {
            record.lock().unwrap().push(format!("{path}: {why}"));
        });
        let pipes = Pipes::new(b"");
        let code = run(&binder, &[file.path()], pipes.io(), Some(&opener));
        assert_eq!(code, Ok(0));
        assert_eq!(pipes.output().0, "firstfirst+more");
        assert_eq!(std::fs::read(&file.0).unwrap(), b"");
        assert_eq!(
            *refused.lock().unwrap(),
            [format!("{}: invalid mode \"a\"", file.path())]
        );

        // AOSP `cmd`'s `mActive`: nothing is opened once the handler has returned.
        let late = opener.state.open(&file.path(), "r");
        assert!(matches!(late, Err(OpenRefusal::NotRunning)), "{late:?}");
    }

    /// AC-24.8: without an opener the request carries no callback.
    #[test]
    #[serial_test::serial(binder)]
    fn open_file_without_a_callback_is_invalid_operation() {
        let binder = service(|cmd| match cmd.open_file("/dev/null", "r") {
            Err(StatusCode::InvalidOperation) => Ok(0),
            other => {
                write!(cmd.stderr(), "{other:?}")?;
                Ok(1)
            }
        });
        let pipes = Pipes::new(b"");
        assert_eq!(run(&binder, &[], pipes.io(), None), Ok(0));
    }
}
