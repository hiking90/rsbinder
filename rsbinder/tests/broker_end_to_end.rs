// Copyright 2022 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Processes that talk through a user-space broker instead of the binder
//! driver (feature `broker`, plan 21).
//!
//! `ProcessState` is one a process, so the test runs itself again as two
//! more processes, their roles given in the environment:
//!
//! * the manager runs a broker on a socket path, connects to it over a
//!   socket pair, and registers as the context manager with an object that
//!   answers three calls;
//! * the client connects by the path, takes handle 0, and makes the calls.
//!
//! What the calls cover: a parcel each way; the caller's process id and
//! user id as the broker read them from the socket; a local object sent in
//! a call and called back from inside the call's handler, which is a call
//! into the thread that waits for the reply; a oneway call; and the same
//! proxy and native code as on the driver, since nothing above the driver
//! knows which it is.

#![cfg(all(feature = "broker", unix))]

use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicI32, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rsbinder::{
    Binder, CallingContext, Interface, Parcel, ParcelFileDescriptor, ProcessState, Remotable,
    Result, SIBinder, StatusCode, TransactionCode, FIRST_CALL_TRANSACTION, FLAG_ONEWAY,
};
use rsbinder_broker::server::{peer_credentials, this_process, Server};

const ROLE: &str = "RSBINDER_BROKER_TEST_ROLE";
const PATH: &str = "RSBINDER_BROKER_TEST_PATH";

const DESCRIPTOR: &str = "rsbinder.test.IBrokerEcho";
/// A string in; `"echo:"` and the string, the caller's pid and uid out.
const TX_ECHO: TransactionCode = FIRST_CALL_TRANSACTION;
/// A binder in; what that binder answers to `TX_ECHO("back")` out.
const TX_CALL_BACK: TransactionCode = FIRST_CALL_TRANSACTION + 1;
/// Oneway: adds the number in to a count `TX_COUNT` reads.
const TX_ADD: TransactionCode = FIRST_CALL_TRANSACTION + 2;
const TX_COUNT: TransactionCode = FIRST_CALL_TRANSACTION + 3;
/// A descriptor in, written to here; the reading end of a pipe this side wrote to out.
const TX_PIPES: TransactionCode = FIRST_CALL_TRANSACTION + 4;
/// A binder made for this reply out, held by nothing here but the reply's parcel.
const TX_MAKE: TransactionCode = FIRST_CALL_TRANSACTION + 5;
/// The fd of a read-only heap that holds [`HEAP_TEXT`] out.
const TX_HEAP: TransactionCode = FIRST_CALL_TRANSACTION + 6;
const HEAP_TEXT: &[u8] = b"read-only through the broker";
/// A count in; that many pipe ends and a binder out: a reply the broker holds a buffer for.
const TX_GIVE_FDS: TransactionCode = FIRST_CALL_TRANSACTION + 7;
/// A descriptor in, dropped.
const TX_TAKE_FD: TransactionCode = FIRST_CALL_TRANSACTION + 8;
/// Oneway: a binder and a flag in; a thread of the manager's then makes [`call`] on it.
const TX_CALL_LATER: TransactionCode = FIRST_CALL_TRANSACTION + 9;
/// Oneway: a binder in. The manager sends it a oneway `TX_TAKE_FD`, then a oneway `TX_ADD` of 7.
const TX_ONEWAY_LATER: TransactionCode = FIRST_CALL_TRANSACTION + 10;
/// How many `TX_CALL_LATER` calls have ended, and the status of the last, out.
const TX_RESULTS: TransactionCode = FIRST_CALL_TRANSACTION + 11;
/// The broker's state, as the manager reads it, out.
const TX_STATE: TransactionCode = FIRST_CALL_TRANSACTION + 12;

/// In the manager: the `TX_CALL_LATER` calls that ended, and the status of the last one.
static LATER_DONE: AtomicU32 = AtomicU32::new(0);
static LATER_STATUS: AtomicI32 = AtomicI32::new(0);

/// The object both sides have: the manager's answers the client, the client's the call back.
struct Echo {
    name: &'static str,
    count: Arc<AtomicU32>,
}

impl Interface for Echo {}

impl Remotable for Echo {
    fn descriptor() -> &'static str {
        DESCRIPTOR
    }

    fn on_transact(
        &self,
        code: TransactionCode,
        reader: &mut Parcel,
        reply: &mut Parcel,
    ) -> Result<()> {
        match code {
            TX_ECHO => {
                let text: String = reader.read()?;
                let caller = CallingContext::current();
                reply.write(&format!("{}:{text}", self.name))?;
                reply.write(&caller.pid)?;
                reply.write(&caller.uid)
            }
            TX_CALL_BACK => {
                let back: SIBinder = reader.read()?;
                let (text, _, _) = echo(&back, "back")?;
                reply.write(&text)
            }
            TX_ADD => {
                let number: u32 = reader.read()?;
                self.count.fetch_add(number, Ordering::SeqCst);
                Ok(())
            }
            TX_COUNT => reply.write(&self.count.load(Ordering::SeqCst)),
            TX_MAKE => reply.write(&object("made")),
            TX_HEAP => {
                use rsbinder::shared_memory::{MemoryHeapBase, FLAG_READ_ONLY};
                let heap = MemoryHeapBase::new(4096, FLAG_READ_ONLY)?;
                heap.write_at(0, HEAP_TEXT)?;
                reply.write(&heap.to_parcel_fd()?)
            }
            TX_PIPES => {
                let mut theirs: ParcelFileDescriptor = reader.read()?;
                theirs
                    .write_all(b"into yours")
                    .map_err(|_| StatusCode::BadFd)?;
                let (read, mut write) = ParcelFileDescriptor::pipe()?;
                write
                    .write_all(b"from mine")
                    .map_err(|_| StatusCode::BadFd)?;
                reply.write(&read)
            }
            TX_GIVE_FDS => {
                let count: u32 = reader.read()?;
                for _ in 0..count {
                    let (read, _write) = ParcelFileDescriptor::pipe()?;
                    reply.write(&read)?;
                }
                reply.write(&object("held"))
            }
            TX_TAKE_FD => {
                let _taken: ParcelFileDescriptor = reader.read()?;
                Ok(())
            }
            TX_CALL_LATER => {
                let target: SIBinder = reader.read()?;
                let with_fd: bool = reader.read()?;
                // From a thread of the manager's: the call is not one made while handling another.
                std::thread::spawn(move || {
                    let status = match call(&target, with_fd) {
                        Ok(()) => 0,
                        Err(status) => i32::from(status),
                    };
                    LATER_STATUS.store(status, Ordering::SeqCst);
                    LATER_DONE.fetch_add(1, Ordering::SeqCst);
                });
                Ok(())
            }
            TX_ONEWAY_LATER => {
                let target: SIBinder = reader.read()?;
                let proxy = target.as_proxy().ok_or(StatusCode::BadType)?;
                let (read, _write) = ParcelFileDescriptor::pipe()?;
                let mut data = proxy.prepare_transact(true)?;
                data.write(&read)?;
                proxy.submit_transact(TX_TAKE_FD, &data, FLAG_ONEWAY)?;
                let mut data = proxy.prepare_transact(true)?;
                data.write(&7u32)?;
                proxy.submit_transact(TX_ADD, &data, FLAG_ONEWAY)?;
                Ok(())
            }
            TX_RESULTS => {
                reply.write(&LATER_DONE.load(Ordering::SeqCst))?;
                reply.write(&LATER_STATUS.load(Ordering::SeqCst))
            }
            TX_STATE => reply.write(&ProcessState::as_self().broker_state()?),
            _ => Err(StatusCode::UnknownTransaction),
        }
    }

    fn on_dump(&self, _writer: &mut dyn std::io::Write, _args: &[String]) -> Result<()> {
        Ok(())
    }
}

fn object(name: &'static str) -> SIBinder {
    let count = Arc::new(AtomicU32::new(0));
    Binder::new(Echo { name, count }).as_binder()
}

/// `TX_ECHO` on `target`: the text, the pid and the uid it answers.
fn echo(target: &SIBinder, text: &str) -> Result<(String, i32, u32)> {
    let proxy = target.as_proxy().ok_or(StatusCode::BadType)?;
    let mut data = proxy.prepare_transact(true)?;
    data.write(&text)?;
    let mut reply = proxy
        .submit_transact(TX_ECHO, &data, 0)?
        .ok_or(StatusCode::UnexpectedNull)?;
    Ok((reply.read()?, reply.read()?, reply.read()?))
}

/// `TX_TAKE_FD` with a pipe end on `target` if `with_fd`, else `TX_COUNT`.
fn call(target: &SIBinder, with_fd: bool) -> Result<()> {
    let proxy = target.as_proxy().ok_or(StatusCode::BadType)?;
    let mut data = proxy.prepare_transact(true)?;
    let code = if with_fd {
        let (read, _write) = ParcelFileDescriptor::pipe()?;
        data.write(&read)?;
        TX_TAKE_FD
    } else {
        TX_COUNT
    };
    proxy.submit_transact(code, &data, 0)?;
    Ok(())
}

/// The manager's process: a broker on `path`, and this process its context manager.
fn manager(path: &Path) -> ! {
    let _ = std::fs::remove_file(path);
    let mut server = Server::new(peer_credentials).expect("a server");
    // A second I/O thread: the threads' connections are spread over the two.
    let mut second = server.another().expect("a second I/O thread");
    std::thread::spawn(move || loop {
        second.turn(None).expect("a turn of the broker");
    });
    // Under another name until the context manager is set: a connect to `path` finds it there.
    let starting = path.with_extension("starting");
    let _ = std::fs::remove_file(&starting);
    server
        .listen(UnixListener::bind(&starting).expect("the socket path"))
        .expect("listening");
    let (mine, theirs) = UnixStream::pair().expect("a socket pair");
    server.adopt(theirs, this_process(), true);
    std::thread::spawn(move || loop {
        server.turn(None).expect("a turn of the broker");
    });

    let process = ProcessState::init_on_broker(mine, 0).expect("the broker's handshake");
    process
        .become_context_manager(object("manager"))
        .expect("the context manager");
    let state = process.broker_state().expect("the manager reads the state");
    // A client may have connected by now: how many processes there are is not this test's.
    assert!(state.starts_with("broker: "), "{state}");
    let me = format!("  pid {} uid ", std::process::id());
    let mine = state.lines().find(|line| line.starts_with(&me));
    assert!(
        mine.is_some_and(|line| line.contains(" manager: ")),
        "{state}"
    );
    std::fs::rename(&starting, path).expect("the socket at its path");
    ProcessState::join_thread_pool().expect("the thread pool");
    unreachable!("the pool serves until the process is killed");
}

/// The client's process: the calls, each checked.
fn client(path: &Path) {
    let path = path.to_str().expect("a path in UTF-8");
    // Threads that race to be first all get the one state: a broker is connected to once.
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| ProcessState::init(path, 0).expect("the broker at the path"));
        }
    });
    let process = ProcessState::init(path, 0).expect("the broker at the path");
    let manager = process.context_object().expect("handle 0");
    let proxy = manager.as_proxy().expect("a proxy for handle 0");
    assert_eq!(
        process.broker_state().err(),
        Some(StatusCode::PermissionDenied),
        "the broker's state is the manager's to read"
    );

    let (text, pid, uid) = echo(&manager, "hello").expect("a call");
    assert_eq!(text, "manager:hello");
    assert_eq!(
        pid,
        std::process::id() as i32,
        "the caller's pid, from the socket"
    );
    assert_eq!(uid, rustix::process::geteuid().as_raw());

    // A local object goes over, and is called from inside the call that carries it.
    let mut data = proxy.prepare_transact(true).expect("a parcel");
    data.write(&object("client"))
        .expect("a binder in the parcel");
    let mut reply = proxy
        .submit_transact(TX_CALL_BACK, &data, 0)
        .expect("a call that calls back")
        .expect("its reply");
    assert_eq!(reply.read::<String>().expect("the text"), "client:back");

    // Oneway calls arrive, each once; the count is the manager's, and outlives a client.
    let count = |proxy: &rsbinder::ProxyHandle| -> u32 {
        let data = proxy.prepare_transact(true).expect("a parcel");
        let reply = proxy.submit_transact(TX_COUNT, &data, 0).expect("a call");
        reply.expect("its reply").read().expect("the count")
    };
    let before = count(proxy);
    for number in [1u32, 20, 300] {
        let mut data = proxy.prepare_transact(true).expect("a parcel");
        data.write(&number).expect("a number");
        let nothing = proxy
            .submit_transact(TX_ADD, &data, FLAG_ONEWAY)
            .expect("a oneway call");
        assert!(nothing.is_none());
    }
    let asked = Instant::now();
    while count(proxy) != before + 321 {
        assert!(
            asked.elapsed() < Duration::from_secs(10),
            "the oneway calls did not arrive"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    // A binder only the reply holds: its owner keeps it before the reply's parcel lets go.
    for _ in 0..20 {
        let data = proxy.prepare_transact(true).expect("a parcel");
        let mut reply = proxy
            .submit_transact(TX_MAKE, &data, 0)
            .expect("a call that makes a binder")
            .expect("its reply");
        let made: SIBinder = reply.read().expect("the binder");
        let (text, ..) = echo(&made, "new").expect("a call on the binder a reply brought");
        assert_eq!(text, "made:new");
    }

    // A descriptor each way: the call's behind earlier frames, the reply's behind a freed parcel.
    for _ in 0..20 {
        let (mut read, write) = ParcelFileDescriptor::pipe().expect("a pipe");
        let mut data = proxy.prepare_transact(true).expect("a parcel");
        data.write(&write).expect("a descriptor in the parcel");
        drop(write);
        let mut reply = proxy
            .submit_transact(TX_PIPES, &data, 0)
            .expect("a call with a descriptor")
            .expect("its reply");
        let mut theirs: ParcelFileDescriptor = reply.read().expect("the descriptor back");
        drop(data);
        let (mut into, mut from) = (String::new(), String::new());
        read.read_to_string(&mut into).expect("what it wrote");
        theirs.read_to_string(&mut from).expect("what it sent");
        assert_eq!((into.as_str(), from.as_str()), ("into yours", "from mine"));
    }

    // A read-only heap's fd, through the broker, is still refused a writable mapping here.
    if rsbinder::shared_memory::is_supported() {
        use rsbinder::shared_memory::{MappedHeap, FLAG_READ_ONLY};
        use std::os::fd::{AsFd, OwnedFd};
        let data = proxy.prepare_transact(true).expect("a parcel");
        let mut reply = proxy
            .submit_transact(TX_HEAP, &data, 0)
            .expect("a call that sends a heap")
            .expect("its reply");
        let fd = OwnedFd::from(reply.read::<ParcelFileDescriptor>().expect("the heap's fd"));
        assert!(rsbinder::fmq::shm::write_refused(fd.as_fd()));
        let size = rustix::param::page_size();
        let writable = MappedHeap::from_fd(fd.try_clone().expect("a dup"), size, 0, 0);
        assert!(writable.is_err(), "a writable mapping of a read-only heap");
        let heap = MappedHeap::from_fd_strict(fd, size, 0, FLAG_READ_ONLY).expect("read-only");
        let mut got = vec![0u8; HEAP_TEXT.len()];
        heap.read_at(0, &mut got).expect("a read");
        assert_eq!(got, HEAP_TEXT);
    }

    // Many calls, larger than one read of the socket.
    let long = "x".repeat(200_000);
    for _ in 0..50 {
        let (text, ..) = echo(&manager, &long).expect("a large call");
        assert_eq!(text.len(), "manager:".len() + long.len());
    }
}

/// Lowers this process's descriptor limit to leave `room` numbers free above the lowest free one.
fn leave_room(room: u64) {
    use rustix::process::{getrlimit, setrlimit, Resource, Rlimit};
    use std::os::fd::AsRawFd;
    let limit = getrlimit(Resource::Nofile);
    // Up first, for the number to count from to be had.
    let raised = Rlimit {
        current: limit.maximum,
        maximum: limit.maximum,
    };
    setrlimit(Resource::Nofile, raised).expect("the descriptor limit back up");
    let lowest = std::fs::File::open("/dev/null")
        .expect("a descriptor")
        .as_raw_fd();
    let lowered = Rlimit {
        current: Some(lowest as u64 + room),
        maximum: limit.maximum,
    };
    setrlimit(Resource::Nofile, lowered).expect("a lower descriptor limit");
}

/// Waits up to ten seconds for `done`.
fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    let began = Instant::now();
    while !done() {
        assert!(began.elapsed() < Duration::from_secs(10), "{what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A client out of descriptor numbers: each delivery with some fails alone, as on the C driver.
fn nofile_client(path: &Path) {
    let path = path.to_str().expect("a path in UTF-8");
    let process = ProcessState::init(path, 0).expect("the broker at the path");
    let manager = process.context_object().expect("handle 0");
    let proxy = manager.as_proxy().expect("a proxy for handle 0");
    let count = Arc::new(AtomicU32::new(0));
    let mine = Binder::new(Echo {
        name: "nofile",
        count: count.clone(),
    })
    .as_binder();
    std::thread::spawn(ProcessState::join_thread_pool);
    let results = || -> (u32, i32) {
        let data = proxy.prepare_transact(true).expect("a parcel");
        let mut reply = proxy
            .submit_transact(TX_RESULTS, &data, 0)
            .expect("a call")
            .expect("its reply");
        (
            reply.read().expect("a count"),
            reply.read().expect("a status"),
        )
    };
    // The manager calls `mine`, on this process's looper; what the call came to.
    let call_later = |with_fd: bool| -> StatusCode {
        let (done, _) = results();
        let mut data = proxy.prepare_transact(true).expect("a parcel");
        data.write(&mine).expect("the binder");
        data.write(&with_fd).expect("the flag");
        proxy
            .submit_transact(TX_CALL_LATER, &data, FLAG_ONEWAY)
            .expect("a oneway call");
        let mut status = 0;
        eventually("the manager's call to this process ended", || {
            let (now, last) = results();
            status = last;
            now == done + 1
        });
        StatusCode::from(status)
    };
    let state_line = || -> String {
        let data = proxy.prepare_transact(true).expect("a parcel");
        let mut reply = proxy
            .submit_transact(TX_STATE, &data, 0)
            .expect("a call")
            .expect("its reply");
        let state: String = reply.read().expect("the state");
        let me = format!("  pid {} uid ", std::process::id());
        let line = state.lines().find(|line| line.starts_with(&me));
        line.expect("this process in the state").to_owned()
    };
    assert_eq!(call_later(false), StatusCode::Ok, "the looper reads");

    leave_room(0);
    // A call fails its caller as `BR_FAILED_REPLY` does; the looper takes the next one.
    assert_eq!(call_later(true), StatusCode::FailedTransaction);
    assert_eq!(call_later(false), StatusCode::Ok, "the looper reads on");
    // A oneway call: the next one for the same object is delivered.
    let mut data = proxy.prepare_transact(true).expect("a parcel");
    data.write(&mine).expect("the binder");
    proxy
        .submit_transact(TX_ONEWAY_LATER, &data, FLAG_ONEWAY)
        .expect("a oneway call");
    eventually("the oneway call after the lost one arrived", || {
        count.load(Ordering::SeqCst) == 7
    });

    // A reply of two, one number free: Linux installs one (`MSG_CTRUNC`), which is then closed.
    leave_room(1);
    let mut data = proxy.prepare_transact(true).expect("a parcel");
    data.write(&2u32).expect("a count");
    let lost = proxy.submit_transact(TX_GIVE_FDS, &data, 0);
    assert_eq!(lost.err(), Some(StatusCode::FailedTransaction));
    drop(std::fs::File::open("/dev/null").expect("the number the lost reply took is free"));
    assert_eq!(call_later(false), StatusCode::Ok, "the thread calls on");

    // Every lost delivery returned its buffer: nothing of this process's receiving room is taken.
    let line = state_line();
    assert!(line.contains(" receiving 0/"), "{line}");
    assert!(line.contains(" parcels held 0,"), "{line}");
}

/// Not a test of its own: the body of the two other processes, by the role in the environment.
#[test]
fn role() {
    let Ok(role) = std::env::var(ROLE) else {
        return;
    };
    let path = PathBuf::from(std::env::var(PATH).expect("the socket path"));
    match role.as_str() {
        "manager" => manager(&path),
        "client" => client(&path),
        "nofile" => nofile_client(&path),
        other => panic!("no role {other}"),
    }
}

fn spawn(role: &str, path: &Path) -> Child {
    Command::new(std::env::current_exe().expect("this test's binary"))
        .args(["--exact", "role", "--nocapture", "--test-threads", "1"])
        .env(ROLE, role)
        .env(PATH, path)
        .spawn()
        .expect("a process")
}

/// Kills the manager when the test ends, however it ends.
struct Killed(Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A manager on a socket path of its own, `name` in it; killed when dropped.
fn start_manager(name: &str) -> (Killed, PathBuf) {
    let file = format!("rsbinder-broker-{name}-{}", std::process::id());
    let path = std::env::temp_dir().join(file);
    let manager = Killed(spawn("manager", &path));
    let started = Instant::now();
    while UnixStream::connect(&path).is_err() {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "the broker did not start"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    (manager, path)
}

#[test]
fn processes_call_each_other_through_a_broker() {
    if std::env::var(ROLE).is_ok() {
        return;
    }
    let (_manager, path) = start_manager("e2e");
    // Twice: a second client finds the manager as the first left it.
    for _ in 0..2 {
        let status = spawn("client", &path).wait().expect("the client's end");
        assert!(status.success(), "the client failed: {status}");
    }
    let _ = std::fs::remove_file(&path);
}

/// On Apple systems such a delivery costs the thread its connection instead (`socket` module).
#[test]
#[cfg(not(target_vendor = "apple"))]
fn a_delivery_whose_descriptors_the_receiver_cannot_take_fails_alone() {
    if std::env::var(ROLE).is_ok() {
        return;
    }
    let (_manager, path) = start_manager("nofile");
    let status = spawn("nofile", &path).wait().expect("the client's end");
    assert!(status.success(), "the client failed: {status}");
    let _ = std::fs::remove_file(&path);
}
