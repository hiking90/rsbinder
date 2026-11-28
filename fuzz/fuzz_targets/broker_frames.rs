// Copyright 2026 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Fuzz target: arbitrary bytes as what a set of processes does to a broker
//! — connect, send a frame on a process's or a thread's connection, say a
//! thread reads, close either kind of connection. Property: no input makes
//! the broker's state panic.
//!
//! Each step is one byte that picks what happens and one that picks to
//! whom; a frame follows as a header and a body, as on the wire. A `Wait`
//! is sent with the count of frames the thread was really sent, since one
//! that is off by a frame never makes a thread wait and the calls behind it
//! would go untried. A frame that breaks the protocol closes its connection,
//! as whatever owns the sockets does.

#![no_main]

use libfuzzer_sys::fuzz_target;
use rsbinder_broker::broker::{Action, Broker, Peer, ProcessId, ThreadId};
use rsbinder_broker::wire::{Header, ToBroker, HEADER_LEN, VERSION};

#[derive(Default)]
struct World {
    broker: Broker<()>,
    processes: Vec<ProcessId>,
    /// Each thread, and the frames written to its connection so far.
    threads: Vec<(ThreadId, u64)>,
}

impl World {
    /// Counts what was written to each thread, and forgets the threads the broker closed.
    fn take(&mut self, out: Vec<Action<()>>) {
        for action in out {
            match action {
                Action::ToThread { thread, frames, .. } => {
                    let written = frames_in(&frames);
                    for (known, sent) in &mut self.threads {
                        if *known == thread {
                            *sent += written;
                        }
                    }
                }
                Action::CloseThread(thread) => self.threads.retain(|(known, _)| *known != thread),
                Action::ToProcess { .. } => {}
            }
        }
    }
}

/// How many frames `bytes`, frames back to back as the broker writes them, hold.
fn frames_in(mut bytes: &[u8]) -> u64 {
    let mut count = 0;
    while let Some(header) = bytes.first_chunk::<HEADER_LEN>() {
        let Ok(header) = Header::decode(*header) else { break };
        let Some(rest) = bytes.get(HEADER_LEN + header.body_len as usize..) else { break };
        bytes = rest;
        count += 1;
    }
    count
}

/// The next frame of the input, with its header, or `None` at the end of it or at bytes that
/// are no frame a process sends.
fn frame<'a>(rest: &mut &'a [u8]) -> Option<(Header, ToBroker<'a>)> {
    let header = Header::decode(*rest.first_chunk::<HEADER_LEN>()?).ok()?;
    let body = rest.get(HEADER_LEN..HEADER_LEN + header.body_len as usize)?;
    *rest = &rest[HEADER_LEN + body.len()..];
    Some((header, ToBroker::decode(header, body).ok()?))
}

fuzz_target!(|data: &[u8]| {
    let mut world = World::default();
    let mut rest = data;
    while let [what, whom, tail @ ..] = rest {
        rest = tail;
        let mut out = Vec::new();
        match what % 6 {
            0 if world.processes.len() < 8 => {
                let peer = Peer { pid: i32::from(*whom), euid: 1000 };
                let process = world.broker.connect(peer, whom & 1 == 1);
                let hello = ToBroker::Hello { version: VERSION, receive_limit: 1 << 16 };
                if world.broker.process_frame(process, hello, &mut out).is_ok() {
                    world.processes.push(process);
                }
            }
            1 if !world.processes.is_empty() => {
                let at = usize::from(*whom) % world.processes.len();
                let Some((_, frame)) = frame(&mut rest) else { return };
                match world.broker.process_frame(world.processes[at], frame, &mut out) {
                    Ok(Some(thread)) => world.threads.push((thread, 0)),
                    Ok(None) => {}
                    Err(_) => {
                        let process = world.processes.swap_remove(at);
                        world.broker.process_closed(process, &mut out);
                    }
                }
            }
            2 | 3 if !world.threads.is_empty() => {
                let at = usize::from(*whom) % world.threads.len();
                let (thread, sent) = world.threads[at];
                let (descriptors, frame) = if what % 6 == 3 {
                    (0, ToBroker::Wait { consumed: sent })
                } else {
                    let Some((header, frame)) = frame(&mut rest) else { return };
                    (usize::from(header.fd_count), frame)
                };
                let descriptors = vec![(); descriptors];
                if world.broker.thread_frame(thread, frame, descriptors, &mut out).is_err() {
                    world.threads.swap_remove(at);
                    world.broker.thread_closed(thread, &mut out);
                }
            }
            4 if !world.threads.is_empty() => {
                let (thread, _) = world.threads.swap_remove(usize::from(*whom) % world.threads.len());
                world.broker.thread_closed(thread, &mut out);
            }
            5 if !world.processes.is_empty() => {
                let at = usize::from(*whom) % world.processes.len();
                let process = world.processes.swap_remove(at);
                world.broker.process_closed(process, &mut out);
            }
            _ => {}
        }
        world.take(out);
    }
});
