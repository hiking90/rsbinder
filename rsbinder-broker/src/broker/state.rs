// Copyright 2026 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! What the broker holds, as text: the answer to [`ToBroker::State`], and
//! what the driver's `stats` file in binderfs is to a kernel binder device.
//!
//! One line for the whole, then one for each process, in the order they
//! connected. It is for a person who asks why a call does not arrive or what
//! a process keeps alive; the wording may change with any release.
//!
//! [`ToBroker::State`]: crate::wire::ToBroker::State

use std::fmt::Write;

use super::{Broker, ProcessId, EPERM};
use crate::wire::MAX_BODY;

impl<D> Broker<D> {
    /// The text for `asker`, with 0; or `-EPERM` and nothing for a process that is not the manager.
    pub(super) fn state_text(&self, asker: ProcessId) -> (i32, String) {
        let manager = self.context_manager.and_then(|id| self.owner(id));
        if manager != Some(asker) {
            return (-EPERM, String::new());
        }
        let mut text = String::new();
        // Writing to a `String` does not fail.
        let _ = writeln!(
            text,
            "broker: {} processes, {} threads, {} nodes, {} calls not yet delivered or answered, \
             {} death requests",
            self.processes.len(),
            self.threads.len(),
            self.nodes.len(),
            self.calls.len(),
            self.deaths.len(),
        );
        let mut processes: Vec<_> = self.processes.iter().collect();
        processes.sort_by_key(|(id, _)| **id);
        for (id, state) in processes {
            let threads = state.threads.iter().filter_map(|t| self.threads.get(t));
            let (mut loopers, mut busy) = (0, 0);
            for thread in threads {
                loopers += usize::from(thread.looper);
                busy += usize::from(!thread.stack.is_empty());
            }
            let role = match (manager == Some(*id), state.local) {
                (true, _) => " manager",
                (false, true) => " local",
                (false, false) => "",
            };
            let _ = writeln!(
                text,
                "  pid {} uid {}{role}: threads {} (loopers {loopers}, waiting {}, in a call \
                 {busy}), asked to start {}/{}, handles {}, own nodes {}, receiving {}/{} bytes \
                 (oneway {}), parcels held {}, queued {}, deaths not acknowledged {}",
                state.peer.pid,
                state.peer.euid,
                state.threads.len(),
                state.waiting.len(),
                state.started,
                state.max_threads,
                state.handles.count(),
                state.nodes.len(),
                state.used,
                state.receive_limit,
                state.used_oneway,
                state.buffers.len(),
                state.todo.len(),
                state.delivered.len(),
            );
        }
        (0, fit(text, STATE_ROOM))
    }
}

/// The text one `FromBroker::State` frame holds: its body less the status and the length.
const STATE_ROOM: usize = MAX_BODY - 8;

/// What the cut text ends with.
const CUT: &str = "  (cut: the rest is more than one frame holds)\n";

/// `text`, cut at a line's end to fit `room` bytes with a last line that says so.
fn fit(mut text: String, room: usize) -> String {
    if text.len() <= room {
        return text;
    }
    let mut end = room.saturating_sub(CUT.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let end = text[..end].rfind('\n').map_or(0, |at| at + 1);
    text.truncate(end);
    text.push_str(CUT);
    text
}

#[cfg(test)]
mod tests {
    use super::super::tests::{Got, Net};
    use crate::wire::{FromBroker, ToBroker};

    #[test]
    fn the_manager_reads_the_state_and_no_other_process_does() {
        let mut net = Net::default();
        let (manager, _) = net.manager();
        let client = net.join(7, 1000, false);
        let Some(Got::State(0, text)) = net.ask(manager, ToBroker::State).pop() else {
            panic!("no state for the manager");
        };
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3, "{text}");
        assert!(lines[0].starts_with("broker: 2 processes, "), "{text}");
        assert!(lines[1].contains(" manager: "), "{text}");
        assert!(lines[1].contains("own nodes 1"), "{text}");
        assert!(!lines[2].contains(" manager"), "{text}");
        assert_eq!(
            net.ask(client, ToBroker::State),
            [Got::State(-super::EPERM, String::new())]
        );
    }

    /// A text over a frame is cut at a line's end, says so, and is a frame at its longest.
    #[test]
    fn a_state_over_one_frame_is_cut_to_fit_it() {
        let line = format!("{}\n", "x".repeat(super::CUT.len()));
        let text = line.repeat(3);
        assert_eq!(super::fit(text.clone(), text.len()), text);
        let cut = super::fit(text, super::CUT.len() + line.len() + 5);
        assert_eq!(cut, format!("{line}{}", super::CUT));
        let mut bytes = Vec::new();
        let longest = vec![b'x'; super::STATE_ROOM];
        let state = |text| FromBroker::State { status: 0, text };
        assert!(state(&longest).encode(&mut bytes).is_ok());
        let over = vec![b'x'; super::STATE_ROOM + 1];
        assert!(state(&over).encode(&mut bytes).is_err());
    }
}
