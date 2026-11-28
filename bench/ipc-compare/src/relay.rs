//! B13: what a call costs when a relay process stands between the caller and the server
//! (plan 21, step 0-B).
//!
//! No binder rule is in it: the relay finds a waiting server thread, forwards the call's bytes
//! to it and the reply's bytes back. That is the least a broker in the call path does, so the
//! rows are a floor for one, not a forecast of it. The shape is the plan's: a process holds one
//! connection, each of its threads gets its own by a `socketpair` handed over that one
//! (`SCM_RIGHTS`), and a server thread says it waits in the write that carries its reply.
//!
//! `--impl uds-direct` is the same frames on a connection from the caller to the server, the
//! two-switch round trip the relay's four are set against.

use std::collections::{HashMap, VecDeque};
use std::io::{self, IoSlice, IoSliceMut, Read, Write};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustix::event::epoll;
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer, SendAncillaryMessage, SendFlags,
};

use crate::common::{histogram, merge_sum, now_ns, pin, pin_server, stamp, wait_for_start, Args, Record, Row};

/// `len: u32, kind: u32, id: u64`, little-endian, then `len` bytes.
const HEADER: usize = 16;

const HELLO_SERVER: u32 = 1;
const HELLO_CLIENT: u32 = 2;
/// On a process connection, with the thread connection's other end as its one fd.
const ADD_THREAD: u32 = 3;
/// The relay's first frame on a thread connection it took.
const THREAD_OK: u32 = 4;
/// A server thread reads next: the relay may give it a call.
const WAIT: u32 = 5;
const CALL: u32 = 6;
const REPLY: u32 = 7;

const NO_ROLE: u8 = 0;
const SERVER: u8 = 1;
const CLIENT: u8 = 2;

fn address(name: &str) -> io::Result<SocketAddr> {
    SocketAddr::from_abstract_name(name)
}

fn header(kind: u32, len: usize) -> [u8; HEADER] {
    let mut h = [0u8; HEADER];
    h[0..4].copy_from_slice(&(len as u32).to_le_bytes());
    h[4..8].copy_from_slice(&kind.to_le_bytes());
    h
}

fn kind_of(frame: &[u8]) -> u32 {
    u32::from_le_bytes(frame[4..8].try_into().expect("4 bytes"))
}

fn bad(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.to_string())
}

/// Reads one frame to the front of `buf`, which only ever grows, and returns its length;
/// `None` when the peer closed between frames.
fn read_frame(mut stream: &UnixStream, buf: &mut Vec<u8>) -> io::Result<Option<usize>> {
    if buf.len() < HEADER {
        buf.resize(HEADER, 0);
    }
    let mut got = 0;
    while got < HEADER {
        match stream.read(&mut buf[got..HEADER])? {
            0 if got == 0 => return Ok(None),
            0 => return Err(io::ErrorKind::UnexpectedEof.into()),
            n => got += n,
        }
    }
    let total = HEADER + u32::from_le_bytes(buf[0..4].try_into().expect("4 bytes")) as usize;
    if buf.len() < total {
        buf.resize(total, 0);
    }
    stream.read_exact(&mut buf[HEADER..total])?;
    Ok(Some(total))
}

fn send_with_fd(stream: &UnixStream, kind: u32, fd: BorrowedFd<'_>) -> io::Result<()> {
    let frame = header(kind, 0);
    let mut space = [MaybeUninit::<u8>::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut ancillary = SendAncillaryBuffer::new(&mut space);
    let fds = [fd];
    if !ancillary.push(SendAncillaryMessage::ScmRights(&fds)) {
        return Err(bad("no room for the fd"));
    }
    let sent = rustix::net::sendmsg(stream, &[IoSlice::new(&frame)], &mut ancillary, SendFlags::empty())?;
    if sent != HEADER {
        return Err(bad("a header sent in part"));
    }
    Ok(())
}

/// A header-only frame of a process connection and the fd it carried, if any.
fn receive_with_fd(stream: &UnixStream) -> io::Result<Option<([u8; HEADER], Option<OwnedFd>)>> {
    let mut frame = [0u8; HEADER];
    let mut space = [MaybeUninit::<u8>::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut ancillary = RecvAncillaryBuffer::new(&mut space);
    let got = rustix::net::recvmsg(
        stream,
        &mut [IoSliceMut::new(&mut frame)],
        &mut ancillary,
        RecvFlags::CMSG_CLOEXEC,
    )?
    .bytes;
    if got == 0 {
        return Ok(None);
    }
    let mut fd = None;
    for message in ancillary.drain() {
        if let RecvAncillaryMessage::ScmRights(fds) = message {
            fd = fds.into_iter().next();
        }
    }
    if got < HEADER {
        let mut stream = stream;
        stream.read_exact(&mut frame[got..])?;
    }
    Ok(Some((frame, fd)))
}

/// A thread's own connection to the relay: one end of a `socketpair`, the other handed over
/// the process connection, returned once the relay has answered on it.
fn thread_connection(process: &Mutex<UnixStream>) -> io::Result<UnixStream> {
    let (mine, theirs) = UnixStream::pair()?;
    send_with_fd(&process.lock().expect("process connection"), ADD_THREAD, theirs.as_fd())?;
    drop(theirs);
    let mut answer = [0u8; HEADER];
    (&mine).read_exact(&mut answer)?;
    if kind_of(&answer) != THREAD_OK {
        return Err(bad("the relay did not take the thread connection"));
    }
    Ok(mine)
}

// ---------------------------------------------------------------------------- the relay

struct Conn {
    id: u64,
    stream: UnixStream,
    role: AtomicU8,
    is_thread: bool,
    /// Two loops may forward to one connection; a frame is written whole.
    writing: Mutex<()>,
}

impl Conn {
    /// A peer that went away is not the relay's failure: the frame is dropped.
    fn send(&self, frame: &[u8]) {
        let _one_writer = self.writing.lock().expect("write lock");
        let _ = (&self.stream).write_all(frame);
    }
}

#[derive(Default)]
struct Routing {
    idle: VecDeque<Arc<Conn>>,
    pending: VecDeque<(Arc<Conn>, Vec<u8>)>,
    /// The caller a server thread is answering, by that thread's connection.
    answering: HashMap<u64, Arc<Conn>>,
}

struct Loop {
    epoll: OwnedFd,
    conns: Mutex<HashMap<u64, Arc<Conn>>>,
}

struct Relay {
    loops: Vec<Loop>,
    next_id: AtomicU64,
    /// The one lock around what a call changes; no read or write is made under it.
    routing: Mutex<Routing>,
}

/// The listener's id in the first loop; connections count from 1.
const LISTENER: u64 = 0;

impl Relay {
    /// A connection stays with the loop it is given to, so its frames are taken in order.
    fn adopt(&self, stream: UnixStream, role: u8, is_thread: bool) -> io::Result<Arc<Conn>> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let conn = Arc::new(Conn { id, stream, role: AtomicU8::new(role), is_thread, writing: Mutex::new(()) });
        let home = &self.loops[id as usize % self.loops.len()];
        home.conns.lock().expect("connections").insert(id, Arc::clone(&conn));
        epoll::add(&home.epoll, &conn.stream, epoll::EventData::new_u64(id), epoll::EventFlags::IN)?;
        Ok(conn)
    }

    /// One frame of `conn`; `false` when it closed.
    fn turn(&self, conn: &Arc<Conn>, buf: &mut Vec<u8>) -> io::Result<bool> {
        if !conn.is_thread {
            let Some((frame, fd)) = receive_with_fd(&conn.stream)? else { return Ok(false) };
            match kind_of(&frame) {
                HELLO_SERVER => conn.role.store(SERVER, Ordering::Relaxed),
                HELLO_CLIENT => conn.role.store(CLIENT, Ordering::Relaxed),
                ADD_THREAD => {
                    let fd = fd.ok_or_else(|| bad("ADD_THREAD without an fd"))?;
                    let thread = self.adopt(UnixStream::from(fd), conn.role.load(Ordering::Relaxed), true)?;
                    thread.send(&header(THREAD_OK, 0));
                }
                _ => return Err(bad("an unknown frame on a process connection")),
            }
            return Ok(true);
        }
        let Some(total) = read_frame(&conn.stream, buf)? else { return Ok(false) };
        let frame = &buf[..total];
        match kind_of(frame) {
            WAIT => {
                let call = {
                    let mut routing = self.routing.lock().expect("routing");
                    match routing.pending.pop_front() {
                        Some((caller, call)) => {
                            routing.answering.insert(conn.id, caller);
                            Some(call)
                        }
                        None => {
                            routing.idle.push_back(Arc::clone(conn));
                            None
                        }
                    }
                };
                if let Some(call) = call {
                    conn.send(&call);
                }
            }
            CALL => {
                let server = {
                    let mut routing = self.routing.lock().expect("routing");
                    match routing.idle.pop_front() {
                        Some(server) => {
                            routing.answering.insert(server.id, Arc::clone(conn));
                            Some(server)
                        }
                        None => {
                            routing.pending.push_back((Arc::clone(conn), frame.to_vec()));
                            None
                        }
                    }
                };
                if let Some(server) = server {
                    server.send(frame);
                }
            }
            REPLY => {
                let caller = self.routing.lock().expect("routing").answering.remove(&conn.id);
                if let Some(caller) = caller {
                    caller.send(frame);
                }
            }
            _ => return Err(bad("an unknown frame on a thread connection")),
        }
        Ok(true)
    }

    fn serve(&self, index: usize, listener: Option<&UnixListener>) -> io::Result<()> {
        let home = &self.loops[index];
        let mut events: Vec<epoll::Event> = Vec::with_capacity(64);
        let mut buf = Vec::new();
        loop {
            events.clear();
            match epoll::wait(&home.epoll, rustix::buffer::spare_capacity(&mut events), None) {
                Err(rustix::io::Errno::INTR) => continue,
                waited => {
                    waited?;
                }
            }
            for event in &events {
                let id = { event.data }.u64();
                if id == LISTENER {
                    if let Some(listener) = listener {
                        let (stream, _) = listener.accept()?;
                        self.adopt(stream, NO_ROLE, false)?;
                    }
                    continue;
                }
                let Some(conn) = home.conns.lock().expect("connections").get(&id).cloned() else { continue };
                if !self.turn(&conn, &mut buf)? {
                    let _ = epoll::delete(&home.epoll, &conn.stream);
                    home.conns.lock().expect("connections").remove(&id);
                }
            }
        }
    }
}

/// `relay-broker --name N --threads T`: `--cpus a,b` pins loop `i` to the `i`-th of them,
/// otherwise `--cpu`/`--pin no` as a server's.
pub fn broker(a: &Args) -> io::Result<()> {
    let threads = a.num("threads", 1).max(1) as usize;
    let cpus = if a.has("cpus") { a.cpus("cpus", "") } else { Vec::new() };
    if cpus.is_empty() {
        pin_server(a);
    }
    let listener = UnixListener::bind_addr(&address(&a.str("name", ""))?)?;
    let loops = (0..threads)
        .map(|_| Ok(Loop { epoll: epoll::create(epoll::CreateFlags::CLOEXEC)?, conns: Mutex::default() }))
        .collect::<io::Result<Vec<_>>>()?;
    let relay = Arc::new(Relay { loops, next_id: AtomicU64::new(LISTENER + 1), routing: Mutex::default() });
    epoll::add(&relay.loops[0].epoll, &listener, epoll::EventData::new_u64(LISTENER), epoll::EventFlags::IN)?;
    for index in 1..threads {
        let relay = Arc::clone(&relay);
        let cpu = cpus.get(index % cpus.len().max(1)).copied();
        std::thread::spawn(move || {
            if let Some(cpu) = cpu {
                pin(cpu);
            }
            if let Err(e) = relay.serve(index, None) {
                eprintln!("relay-broker loop {index}: {e}");
                std::process::exit(1);
            }
        });
    }
    if let Some(&cpu) = cpus.first() {
        pin(cpu);
    }
    println!("READY");
    io::stdout().flush().ok();
    relay.serve(0, Some(&listener))
}

// ---------------------------------------------------------------------------- the two ends

/// Answers each call with its own bytes. Through the relay, the reply and the word that this
/// thread waits again go in one write.
fn serve_calls(stream: UnixStream, through_relay: bool) -> io::Result<()> {
    let mut buf = Vec::new();
    if through_relay {
        (&stream).write_all(&header(WAIT, 0))?;
    }
    while let Some(total) = read_frame(&stream, &mut buf)? {
        buf[4..8].copy_from_slice(&REPLY.to_le_bytes());
        let mut end = total;
        if through_relay {
            end += HEADER;
            if buf.len() < end {
                buf.resize(end, 0);
            }
            buf[total..end].copy_from_slice(&header(WAIT, 0));
        }
        (&stream).write_all(&buf[..end])?;
    }
    Ok(())
}

/// `relay-server --name N --threads K [--direct yes]`.
pub fn server(a: &Args) -> io::Result<()> {
    pin_server(a);
    let name = a.str("name", "");
    if a.str("direct", "no") == "yes" {
        let listener = UnixListener::bind_addr(&address(&format!("{name}.direct"))?)?;
        println!("READY");
        io::stdout().flush().ok();
        loop {
            let (stream, _) = listener.accept()?;
            std::thread::spawn(move || {
                if let Err(e) = serve_calls(stream, false) {
                    eprintln!("relay-server: {e}");
                }
            });
        }
    }
    let process = Mutex::new(UnixStream::connect_addr(&address(&name)?)?);
    process.lock().expect("process connection").write_all(&header(HELLO_SERVER, 0))?;
    let mut threads = Vec::new();
    for _ in 0..a.num("threads", 1).max(1) {
        let stream = thread_connection(&process)?;
        threads.push(std::thread::spawn(move || serve_calls(stream, true)));
    }
    println!("READY");
    io::stdout().flush().ok();
    for thread in threads {
        if let Ok(Err(e)) = thread.join() {
            eprintln!("relay-server: {e}");
        }
    }
    Ok(())
}

/// `relay-client`: `--count` calls of `--size` bytes. Through the relay it first makes and drops
/// `--connections` thread connections and reports what one took.
pub fn client(a: &Args) -> io::Result<()> {
    pin(a.num("cpu", 2) as usize);
    let name = a.str("name", "");
    let size = a.num("size", 64) as usize;
    let count = a.num("count", 0);
    let warmup = a.num("warmup", 0);
    let mut extra = String::new();
    let mut process = None;
    let stream = if a.str("direct", "no") == "yes" {
        UnixStream::connect_addr(&address(&format!("{name}.direct"))?)?
    } else {
        let held = process.insert(Mutex::new(UnixStream::connect_addr(&address(&name)?)?));
        held.lock().expect("process connection").write_all(&header(HELLO_CLIENT, 0))?;
        let mut made = histogram();
        for _ in 0..a.num("connections", 200) {
            let start = now_ns();
            let connection = thread_connection(held)?;
            made.saturating_record((now_ns() - start).max(1));
            drop(connection);
        }
        if !made.is_empty() {
            extra = format!(
                "thread-connection-p50={}ns/p99={}ns",
                made.value_at_quantile(0.5),
                made.value_at_quantile(0.99)
            );
        }
        thread_connection(held)?
    };
    let mut call = vec![0u8; HEADER + size];
    call[..HEADER].copy_from_slice(&header(CALL, size));
    let mut reply = Vec::new();
    wait_for_start(a);
    let mut record = Record::new(0);
    for seq in 0..count {
        stamp(&mut call[HEADER..], seq);
        let start = now_ns();
        (&stream).write_all(&call)?;
        let total = read_frame(&stream, &mut reply)?;
        let end = now_ns();
        if total != Some(call.len()) {
            eprintln!("relay-client: a reply of {total:?} bytes");
            break;
        }
        record.received += 1;
        if seq >= warmup {
            if record.first_ns == 0 {
                record.first_ns = start;
            }
            record.hist.saturating_record((end - start).max(1));
            record.last_ns = end;
        }
    }
    record.extra = extra;
    println!("{}", record.line());
    drop(process);
    Ok(())
}

// ---------------------------------------------------------------------------- the driver

/// `b13 --impl relay|uds-direct --n N --size S [--relay-threads T] [--relay-cpus a,b|no]
/// [--server-threads K] [--server-pin no]`.
pub fn run(a: &Args) {
    let imp = a.str("impl", "relay");
    let direct = imp == "uds-direct";
    let n = a.num("n", 1) as usize;
    let size = a.num("size", 64) as usize;
    let count = a.num("count", 20_000);
    let warmup = a.num("warmup", count / 10);
    let relay_threads = a.num("relay-threads", 1);
    let relay_cpus = a.str("relay-cpus", "6");
    let server_threads = a.num("server-threads", n as u64);
    let server_free = a.str("server-pin", "yes") == "no";
    let client_cpus = a.cpus("consumer-cpus", "2,3,4,5,6,7,0,8");
    let label = if direct { imp.clone() } else { format!("relay-t{relay_threads}") };
    let name = crate::unique_name();
    let row = |hist, calls_per_s, note: String| {
        Row {
            bench: "b13",
            imp: &label,
            wait: "block",
            n,
            size,
            rate: 0,
            count,
            warmup,
            hist,
            mean_ns: None,
            msgs_per_s: calls_per_s,
            failures: 0,
            note,
        }
        .print()
    };

    let mut relay = None;
    if !direct {
        let mut pairs = vec![("name", name.clone()), ("threads", relay_threads.to_string())];
        if relay_cpus == "no" {
            pairs.push(("pin", "no".to_string()));
        } else {
            pairs.push(("cpus", relay_cpus.clone()));
        }
        let peer = crate::spawn("relay-broker", &pairs);
        if peer.wait_for("READY", crate::START).is_none() {
            return row(None, 0.0, "the relay did not start".into());
        }
        relay = Some(peer);
    }
    let mut pairs = vec![
        ("name", name.clone()),
        ("threads", server_threads.to_string()),
        ("cpu", a.num("producer-cpu", 1).to_string()),
        ("direct", if direct { "yes" } else { "no" }.to_string()),
    ];
    if server_free {
        pairs.push(("pin", "no".to_string()));
    }
    let server = crate::spawn("relay-server", &pairs);
    if server.wait_for("READY", crate::START).is_none() {
        return row(None, 0.0, "the server did not start".into());
    }

    let start_at = now_ns() + 2_000_000_000 + n as u64 * 100_000_000;
    let mut clients = Vec::new();
    for i in 0..n {
        let pairs = [
            ("name", name.clone()),
            ("cpu", client_cpus[i % client_cpus.len()].to_string()),
            ("size", size.to_string()),
            ("count", count.to_string()),
            ("warmup", warmup.to_string()),
            ("start-at", start_at.to_string()),
            ("direct", if direct { "yes" } else { "no" }.to_string()),
        ];
        let client = crate::spawn("relay-client", &pairs);
        if client.wait_for("CONNECTED", crate::START).is_none() {
            return row(None, 0.0, format!("caller {i} did not connect"));
        }
        clients.push(client);
    }
    let server_where = if server_free { "server not pinned" } else { "server on one cpu" };
    let relay_where = match (direct, relay_cpus.as_str()) {
        (true, _) => String::new(),
        (false, "no") => "; relay not pinned".to_string(),
        (false, cpus) => format!("; relay on cpu {}", cpus.replace(',', "+")),
    };
    let mut note = vec![format!(
        "{server_where} with {server_threads} threads; {n} callers on {} cpus{relay_where}",
        client_cpus.len().min(n)
    )];
    if now_ns() > start_at {
        note.push("callers connected after the start time".to_string());
    }
    let records = crate::collect(&clients, 0, Duration::from_secs(180), &mut note);
    let (hist, calls_per_s, received) = merge_sum(&records);
    if received < count * n as u64 {
        note.push(format!("{received} of {} calls", count * n as u64));
    }
    for client in clients {
        client.finish(Duration::from_secs(10));
    }
    server.finish(Duration::ZERO);
    drop(relay);
    row(Some(hist), calls_per_s, note.join("; "));
}
