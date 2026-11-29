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
        (0, text)
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{Got, Net};
    use crate::wire::ToBroker;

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
}
