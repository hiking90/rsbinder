// Copyright 2026 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Nodes, handles and the counts between them: the driver's `binder_node`
//! and `binder_ref`, and what it does to the objects of a parcel on the way
//! from one process to another.
//!
//! A node is a local object some process has sent. A handle is another
//! process's number for a node, one for each node the process knows, the
//! lowest free number from 1 (`get_ref_desc_olocked`); 0 is the context
//! manager's alone. Both are counted as the driver counts them:
//!
//! * A handle has a strong and a weak count, moved by `BC_ACQUIRE`,
//!   `BC_RELEASE`, `BC_INCREFS`, `BC_DECREFS` and by each parcel that
//!   delivers it. It goes when both are 0.
//! * A node counts the handles that hold it strongly, and the holds that are
//!   no handle's: a call on its way to it, a parcel that brought it back to
//!   its owner, an acquire its owner has not acknowledged.
//! * The owner is told when the node gains its first reference of a kind
//!   and when it loses the last (`BR_INCREFS`, `BR_ACQUIRE`, `BR_RELEASE`,
//!   `BR_DECREFS`). A change is queued, once for a node however often it
//!   changes, and what is told is what holds when the owner reads the entry
//!   (`BINDER_WORK_NODE` in `binder_thread_read`): a node acquired and
//!   released in between is told nothing. A node first sent in a
//!   transaction is queued for the thread that sent it, ahead of that
//!   transaction's `BR_TRANSACTION_COMPLETE`; a node that loses a
//!   reference, for any thread of its owner.
//! * A node whose owner is gone stays for as long as a handle names it; a
//!   call to it is answered `BR_DEAD_REPLY`.
//! * On the way from one process to another, a local object becomes the
//!   receiver's handle for its node, the node made the first time the object
//!   is sent (`binder_translate_binder`). A handle becomes the receiver's
//!   handle for the same node or, where the receiver owns the node, the
//!   local object again (`binder_translate_handle`). The objects of a parcel
//!   are listed in the order they lie in it, none inside another; a parcel
//!   with one that cannot be translated fails its transaction and gives back
//!   what the objects before it had taken.
//!
//! What a process sends that the driver would log and pass over (a count on
//! a handle it has not, a release it never acquired, a done nobody asked
//! for), the broker passes over too. It also passes over the one count the
//! driver fails the whole write for, the context manager acquiring handle 0.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use super::ids::IdMap;

use super::death::DeathId;
use super::object::{self, Object};
use super::{put, Broker, Owed, ProcessId, ThreadId, Work};
use crate::wire::{FromBroker, Node, Offsets};

// Linux `asm-generic/errno-base.h`, the numbering the wire's statuses use.
const EPERM: i32 = 1;
const EINVAL: i32 = 22;

/// A node, as the broker names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(super) struct NodeId(u64);

/// The driver's `binder_node`.
pub(super) struct NodeState {
    /// The process whose object it is; `None` once that process is gone.
    pub(super) owner: Option<ProcessId>,
    pub(super) name: Node,
    /// `FLAT_BINDER_FLAG_ACCEPTS_FDS` was set when it was first sent: a call to it may carry them.
    pub(super) accepts_fds: bool,
    /// The handles that hold it strongly, one each however often acquired.
    internal_strong: u32,
    /// The strong holds that are no handle's.
    local_strong: u32,
    local_weak: u32,
    /// The processes that have a handle for it.
    refs: BTreeSet<ProcessId>,
    /// The owner has been told to hold a strong reference for the broker.
    has_strong: bool,
    has_weak: bool,
    /// Told, and the owner's `BC_ACQUIRE_DONE` is not in: one of `local_strong` is this.
    pending_strong: bool,
    pending_weak: bool,
    /// The ticket of the one queue entry that tells the owner of a change, when one is queued.
    queued: Option<u64>,
    /// A oneway call for it is queued or delivered, its parcel not yet returned.
    pub(super) oneway_busy: bool,
    /// The oneway calls for it that wait for that parcel, oldest first: the driver's `async_todo`.
    pub(super) oneway_waiting: VecDeque<u64>,
}

/// The driver's `binder_ref`: one process's handle for a node.
pub(super) struct Ref {
    pub(super) node: NodeId,
    pub(super) strong: u32,
    weak: u32,
    /// The request to be told when the node loses its owner, if the process made one.
    pub(super) death: Option<DeathId>,
}

/// The handles of one process.
#[derive(Default)]
pub(super) struct Handles {
    by_handle: BTreeMap<u32, Ref>,
    by_node: IdMap<NodeId, u32>,
    /// The free numbers below `next`; 0 is never one.
    free: BTreeSet<u32>,
    /// One past the highest number given from 1 up.
    next: u32,
}

impl Handles {
    pub(super) fn get(&self, handle: u32) -> Option<&Ref> {
        self.by_handle.get(&handle)
    }

    /// How many handles the process has.
    pub(super) fn count(&self) -> usize {
        self.by_handle.len()
    }

    /// The requests on these handles.
    #[cfg(test)]
    pub(super) fn deaths(&self) -> impl Iterator<Item = DeathId> + '_ {
        self.by_handle.values().filter_map(|held| held.death)
    }

    /// `get_ref_desc_olocked`: the lowest free number from 1; 0 for the manager's node while free.
    fn allot(&mut self, manager: bool) -> Option<u32> {
        if manager && !self.by_handle.contains_key(&0) {
            return Some(0);
        }
        if let Some(handle) = self.free.pop_first() {
            return Some(handle);
        }
        let handle = self.next.max(1);
        self.next = handle.checked_add(1)?;
        Some(handle)
    }
}

/// What a delivered parcel holds until its receiver returns it with `BC_FREE_BUFFER`.
pub(super) struct Buffer {
    /// The node the call is for, held strongly; `None` in a reply.
    pub(super) target: Option<NodeId>,
    pub(super) held: Vec<Held>,
    /// The bytes it takes of its receiver's limit.
    pub(super) size: usize,
    /// It is a oneway call's.
    pub(super) oneway: bool,
}

/// One object of a delivered parcel, as its receiver has it.
pub(super) enum Held {
    /// The receiver's own node: a local count.
    Local { node: NodeId, strong: bool },
    /// A handle of the receiver: a count on it.
    Handle { handle: u32, strong: bool },
}

/// A parcel's objects were not made the receiver's: `BR_FAILED_REPLY`. Nothing of it is left held.
pub(super) struct Refused;

/// `FLAT_BINDER_FLAG_ACCEPTS_FDS`.
const ACCEPTS_FDS: u32 = 0x100;

fn drop_one(count: &mut u32) {
    debug_assert!(*count > 0, "a count released that was not held");
    *count = count.saturating_sub(1);
}

impl<D> Broker<D> {
    fn node_of(&self, owner: ProcessId, ptr: u64) -> Option<NodeId> {
        self.processes.get(&owner)?.nodes.get(&ptr).copied()
    }

    fn new_node(&mut self, owner: ProcessId, name: Node, flags: u32) -> NodeId {
        let id = NodeId(self.id());
        let node = NodeState {
            owner: Some(owner),
            name,
            accepts_fds: flags & ACCEPTS_FDS != 0,
            internal_strong: 0,
            local_strong: 0,
            local_weak: 0,
            refs: BTreeSet::new(),
            has_strong: false,
            has_weak: false,
            pending_strong: false,
            pending_weak: false,
            queued: None,
            oneway_busy: false,
            oneway_waiting: VecDeque::new(),
        };
        self.nodes.insert(id, node);
        if let Some(process) = self.processes.get_mut(&owner) {
            process.nodes.insert(name.ptr, id);
        }
        id
    }

    fn remove_node(&mut self, id: NodeId) {
        let Some(node) = self.nodes.remove(&id) else {
            return;
        };
        if self.context_manager == Some(id) {
            self.context_manager = None;
        }
        if let Some(process) = node.owner.and_then(|owner| self.processes.get_mut(&owner)) {
            process.nodes.remove(&node.name.ptr);
        }
    }

    pub(super) fn ref_mut(&mut self, process: ProcessId, handle: u32) -> Option<&mut Ref> {
        let handles = &mut self.processes.get_mut(&process)?.handles;
        handles.by_handle.get_mut(&handle)
    }

    /// The process that answers for `id`, when it is still there.
    pub(super) fn owner(&self, id: NodeId) -> Option<ProcessId> {
        self.nodes.get(&id)?.owner
    }

    /// The node's entry goes to `thread`'s own queue; an entry it had elsewhere no longer counts.
    fn queue_for_thread(&mut self, id: NodeId, thread: ThreadId) {
        let ticket = self.id();
        let (Some(node), Some(state)) = (self.nodes.get_mut(&id), self.threads.get_mut(&thread))
        else {
            return;
        };
        node.queued = Some(ticket);
        state.owed.push(Owed::Node { node: id, ticket });
    }

    /// The node's entry goes to its owner's queue, for whichever thread reads next.
    fn queue_for_owner(&mut self, id: NodeId) {
        let ticket = self.id();
        let Some(node) = self.nodes.get_mut(&id) else {
            return;
        };
        let Some((owner, process)) = node
            .owner
            .and_then(|owner| Some((owner, self.processes.get_mut(&owner)?)))
        else {
            return;
        };
        node.queued = Some(ticket);
        process.todo.push_back(Work::Node { node: id, ticket });
        self.woken.push(owner);
    }

    /// A queue entry was dropped unread: the node can be queued again.
    pub(super) fn unqueue(&mut self, id: NodeId, ticket: u64) {
        if let Some(node) = self.nodes.get_mut(&id) {
            if node.queued == Some(ticket) {
                node.queued = None;
            }
        }
    }

    /// `binder_inc_node_nilocked`: `internal` is a handle's hold, `target` the thread sending it.
    fn inc_node(
        &mut self,
        id: NodeId,
        strong: bool,
        internal: bool,
        target: Option<ThreadId>,
    ) -> bool {
        let manager = self.context_manager == Some(id);
        let Some(node) = self.nodes.get_mut(&id) else {
            return false;
        };
        if strong {
            if internal {
                // With no thread to tell, a handle's first strong hold needs a strong holder.
                let held = node.internal_strong > 0 || (manager && node.has_strong);
                if target.is_none() && !held {
                    return false;
                }
                node.internal_strong += 1;
            } else {
                node.local_strong += 1;
            }
            if let (false, Some(thread)) = (node.has_strong, target) {
                self.queue_for_thread(id, thread);
            }
        } else {
            if !internal {
                node.local_weak += 1;
            }
            if let (false, None, Some(thread)) = (node.has_weak, node.queued, target) {
                self.queue_for_thread(id, thread);
            }
        }
        true
    }

    /// `binder_dec_node_nilocked`: a last hold of a kind gone, the owner is told or the node goes.
    fn dec_node(&mut self, id: NodeId, strong: bool, internal: bool) {
        let Some(node) = self.nodes.get_mut(&id) else {
            return;
        };
        if strong {
            drop_one(if internal {
                &mut node.internal_strong
            } else {
                &mut node.local_strong
            });
            if node.local_strong > 0 || node.internal_strong > 0 {
                return;
            }
        } else {
            if !internal {
                drop_one(&mut node.local_weak);
            }
            if node.local_weak > 0 || !node.refs.is_empty() {
                return;
            }
        }
        if node.owner.is_some() && (node.has_strong || node.has_weak) {
            if node.queued.is_none() {
                self.queue_for_owner(id);
            }
        } else if node.refs.is_empty() && node.local_strong == 0 && node.local_weak == 0 {
            self.remove_node(id);
        }
    }

    /// `binder_put_node`: the end of a use that held no count. A node nothing came to hold goes.
    fn put_node(&mut self, id: NodeId) {
        self.dec_node(id, false, true);
    }

    /// `BINDER_WORK_NODE`: appends the frames from what the owner was told to what holds; how many.
    pub(super) fn node_work(&mut self, id: NodeId, ticket: u64, frames: &mut Vec<u8>) -> u64 {
        let Some(node) = self.nodes.get_mut(&id) else {
            return 0;
        };
        if node.queued != Some(ticket) {
            return 0;
        }
        node.queued = None;
        let strong = node.internal_strong > 0 || node.local_strong > 0;
        let weak = !node.refs.is_empty() || node.local_weak > 0 || strong;
        let (had_strong, had_weak, name) = (node.has_strong, node.has_weak, node.name);
        // The owner's acknowledgement gives back the count taken here.
        if weak && !had_weak {
            node.pending_weak = true;
            node.local_weak += 1;
        }
        if strong && !had_strong {
            node.pending_strong = true;
            node.local_strong += 1;
        }
        node.has_strong = strong;
        node.has_weak = weak;
        if !weak {
            self.remove_node(id);
        }
        let told = [
            (weak && !had_weak, FromBroker::IncRefs(name)),
            (strong && !had_strong, FromBroker::Acquire(name)),
            (!strong && had_strong, FromBroker::Release(name)),
            (!weak && had_weak, FromBroker::DecRefs(name)),
        ];
        let mut count = 0;
        for (_, frame) in told.into_iter().filter(|(due, _)| *due) {
            put(frames, frame);
            count += 1;
        }
        count
    }

    /// `binder_inc_ref_olocked`: one more count on a handle the process has.
    fn inc_ref(
        &mut self,
        process: ProcessId,
        handle: u32,
        strong: bool,
        target: Option<ThreadId>,
    ) -> bool {
        let Some(held) = self
            .processes
            .get(&process)
            .and_then(|state| state.handles.get(handle))
        else {
            return false;
        };
        let first = if strong {
            held.strong == 0
        } else {
            held.weak == 0
        };
        if first && !self.inc_node(held.node, strong, true, target) {
            return false;
        }
        let Some(held) = self
            .processes
            .get_mut(&process)
            .and_then(|state| state.handles.by_handle.get_mut(&handle))
        else {
            return false;
        };
        let count = if strong {
            &mut held.strong
        } else {
            &mut held.weak
        };
        *count = count.saturating_add(1);
        true
    }

    /// `binder_dec_ref_olocked`: one count less, and the handle gone with its last.
    fn dec_ref(&mut self, process: ProcessId, handle: u32, strong: bool) {
        let Some(held) = self
            .processes
            .get_mut(&process)
            .and_then(|state| state.handles.by_handle.get_mut(&handle))
        else {
            return;
        };
        let count = if strong {
            &mut held.strong
        } else {
            &mut held.weak
        };
        // A count the process does not hold: the driver's "invalid dec".
        if *count == 0 {
            return;
        }
        *count -= 1;
        let (node, last_strong, last) = (
            held.node,
            strong && held.strong == 0,
            held.strong == 0 && held.weak == 0,
        );
        if last_strong {
            self.dec_node(node, true, true);
        }
        if last {
            self.cleanup_ref(process, handle);
        }
    }

    /// `binder_cleanup_ref_olocked`: the handle's number is free again.
    fn cleanup_ref(&mut self, process: ProcessId, handle: u32) {
        let Some(handles) = self
            .processes
            .get_mut(&process)
            .map(|state| &mut state.handles)
        else {
            return;
        };
        let Some(held) = handles.by_handle.remove(&handle) else {
            return;
        };
        handles.by_node.remove(&held.node);
        if handle != 0 {
            handles.free.insert(handle);
        }
        self.drop_ref(process, held);
    }

    /// What a handle that is no more gives back to its node.
    fn drop_ref(&mut self, process: ProcessId, held: Ref) {
        if let Some(death) = held.death {
            self.drop_death(death);
        }
        if held.strong > 0 {
            self.dec_node(held.node, true, true);
        }
        if let Some(node) = self.nodes.get_mut(&held.node) {
            node.refs.remove(&process);
        }
        self.dec_node(held.node, false, true);
    }

    /// `binder_inc_ref_for_node`: a count on the process's handle for `node`, given if it has none.
    fn inc_ref_for_node(
        &mut self,
        process: ProcessId,
        node: NodeId,
        strong: bool,
        target: Option<ThreadId>,
    ) -> Option<u32> {
        let manager = self.context_manager == Some(node);
        let named = self.nodes.get_mut(&node)?;
        let handles = &mut self.processes.get_mut(&process)?.handles;
        let (handle, new) = match handles.by_node.get(&node) {
            Some(handle) => (*handle, false),
            None => {
                let handle = handles.allot(manager)?;
                let held = Ref {
                    node,
                    strong: 0,
                    weak: 0,
                    death: None,
                };
                handles.by_handle.insert(handle, held);
                handles.by_node.insert(node, handle);
                named.refs.insert(process);
                (handle, true)
            }
        };
        if self.inc_ref(process, handle, strong, target) {
            return Some(handle);
        }
        if new {
            self.cleanup_ref(process, handle);
        }
        None
    }

    /// `BC_INCREFS`, `BC_ACQUIRE`, `BC_RELEASE`, `BC_DECREFS`.
    pub(super) fn count(&mut self, process: ProcessId, handle: u32, increment: bool, strong: bool) {
        if increment && handle == 0 {
            if let Some(manager) = self.context_manager {
                // The driver fails the write of a context manager that acquires its own handle.
                if self.owner(manager) == Some(process)
                    || self
                        .inc_ref_for_node(process, manager, strong, None)
                        .is_some()
                {
                    return;
                }
            }
        }
        // A strong count is taken and given back only on a handle held strongly.
        let known = self
            .processes
            .get(&process)
            .and_then(|state| state.handles.get(handle))
            .is_some_and(|held| !strong || held.strong > 0);
        if !known {
            return;
        }
        if increment {
            self.inc_ref(process, handle, strong, None);
        } else {
            self.dec_ref(process, handle, strong);
        }
    }

    /// `BC_ACQUIRE_DONE` (`strong`), `BC_INCREFS_DONE`: the count held for the owner till now goes.
    pub(super) fn count_done(&mut self, process: ProcessId, name: Node, strong: bool) {
        let Some(id) = self.node_of(process, name.ptr) else {
            return;
        };
        let Some(node) = self.nodes.get_mut(&id) else {
            return;
        };
        let pending = if strong {
            &mut node.pending_strong
        } else {
            &mut node.pending_weak
        };
        if node.name.cookie != name.cookie || !*pending {
            return;
        }
        *pending = false;
        self.dec_node(id, strong, false);
    }

    /// `BINDER_SET_CONTEXT_MGR_EXT`: the process's node 0 answers handle 0, held and not told so.
    pub(super) fn make_manager(&mut self, process: ProcessId, flags: u32) {
        let name = Node { ptr: 0, cookie: 0 };
        let id = match self.node_of(process, name.ptr) {
            Some(id) => id,
            None => self.new_node(process, name, flags),
        };
        if let Some(node) = self.nodes.get_mut(&id) {
            node.local_weak += 1;
            node.local_strong += 1;
            node.has_strong = true;
            node.has_weak = true;
        }
        self.context_manager = Some(id);
    }

    /// `BINDER_GET_NODE_INFO_FOR_REF`: status, strong and weak count behind the manager's handle.
    pub(super) fn node_info(&self, process: ProcessId, handle: u32) -> (i32, u32, u32) {
        let manager = self.context_manager.and_then(|id| self.owner(id));
        if manager != Some(process) {
            return (-EPERM, 0, 0);
        }
        let node = self
            .processes
            .get(&process)
            .and_then(|state| state.handles.get(handle))
            .filter(|held| held.strong > 0)
            .and_then(|held| self.nodes.get(&held.node));
        match node {
            Some(node) => (
                0,
                node.local_strong.saturating_add(node.internal_strong),
                node.local_weak,
            ),
            None => (-EINVAL, 0, 0),
        }
    }

    /// `binder_transaction`'s target: the node and owner behind `handle`, or the caller's refusal.
    pub(super) fn target(
        &self,
        from: ProcessId,
        handle: u32,
    ) -> Result<(NodeId, ProcessId), FromBroker<'static>> {
        let node = if handle == 0 {
            self.context_manager.ok_or(FromBroker::DeadReply)?
        } else {
            self.processes
                .get(&from)
                .and_then(|state| state.handles.get(handle))
                .filter(|held| held.strong > 0)
                .map(|held| held.node)
                .ok_or(FromBroker::FailedReply)?
        };
        match self.owner(node) {
            None => Err(FromBroker::DeadReply),
            Some(owner) if owner == from => Err(FromBroker::FailedReply),
            Some(owner) => Ok((node, owner)),
        }
    }

    /// `binder_get_node_refs_for_txn`: a call holds its target strongly until its parcel is back.
    pub(super) fn hold_target(&mut self, node: NodeId) {
        self.inc_node(node, true, false, None);
    }

    /// Makes a parcel's objects `to`'s in place: what it then holds, and its descriptor objects.
    pub(super) fn translate(
        &mut self,
        from: ProcessId,
        thread: ThreadId,
        to: ProcessId,
        data: &mut [u8],
        offsets: Offsets<'_>,
        fds: bool,
    ) -> Result<(Vec<Held>, usize), Refused> {
        let (mut held, mut descriptors) = (Vec::new(), 0);
        // An object starts at or after the end of the one before it.
        let mut least = 0u64;
        for offset in offsets.iter() {
            let step = if offset < least {
                Err(Refused)
            } else {
                self.translate_one(from, thread, to, data, offset, fds)
            };
            match step {
                Ok(Some(one)) => held.push(one),
                Ok(None) => descriptors += 1,
                Err(why) => {
                    self.release_held(to, held);
                    return Err(why);
                }
            }
            least = offset.saturating_add(object::SIZE as u64);
        }
        Ok((held, descriptors))
    }

    fn translate_one(
        &mut self,
        from: ProcessId,
        thread: ThreadId,
        to: ProcessId,
        data: &mut [u8],
        offset: u64,
        fds: bool,
    ) -> Result<Option<Held>, Refused> {
        match object::read(data, offset).ok_or(Refused)? {
            Object::Binder { strong, name } => {
                let node = match self.node_of(from, name.ptr) {
                    Some(id) => id,
                    None => self.new_node(from, name, object::flags(data, offset)),
                };
                let same = self
                    .nodes
                    .get(&node)
                    .is_some_and(|known| known.name.cookie == name.cookie);
                let handle = same
                    .then(|| self.inc_ref_for_node(to, node, strong, Some(thread)))
                    .flatten();
                self.put_node(node);
                let handle = handle.ok_or(Refused)?;
                object::write(data, offset, Object::Handle { strong, handle });
                Ok(Some(Held::Handle { handle, strong }))
            }
            Object::Handle { strong, handle } => {
                let node = self
                    .processes
                    .get(&from)
                    .and_then(|state| state.handles.get(handle))
                    .filter(|held| !strong || held.strong > 0)
                    .map(|held| held.node)
                    .ok_or(Refused)?;
                let known = self.nodes.get(&node).ok_or(Refused)?;
                if known.owner == Some(to) {
                    let name = known.name;
                    self.inc_node(node, strong, false, None);
                    object::write(data, offset, Object::Binder { strong, name });
                    return Ok(Some(Held::Local { node, strong }));
                }
                let handle = self
                    .inc_ref_for_node(to, node, strong, None)
                    .ok_or(Refused)?;
                object::write(data, offset, Object::Handle { strong, handle });
                Ok(Some(Held::Handle { handle, strong }))
            }
            // `binder_translate_fd`: the descriptor itself travels beside the frame.
            Object::Fd if fds => Ok(None),
            Object::Fd => Err(Refused),
        }
    }

    /// `binder_transaction_buffer_release`: a parcel `process` was given holds nothing any more.
    pub(super) fn release(&mut self, process: ProcessId, buffer: Buffer) {
        if let Some(state) = self.processes.get_mut(&process) {
            state.used = state.used.saturating_sub(buffer.size);
            if buffer.oneway {
                state.used_oneway = state.used_oneway.saturating_sub(buffer.size);
            }
        }
        if let Some(target) = buffer.target {
            self.dec_node(target, true, false);
        }
        self.release_held(process, buffer.held);
    }

    pub(super) fn release_held(&mut self, process: ProcessId, held: Vec<Held>) {
        for one in held {
            match one {
                Held::Local { node, strong } => self.dec_node(node, strong, false),
                Held::Handle { handle, strong } => self.dec_ref(process, handle, strong),
            }
        }
    }

    /// `binder_deferred_release`: handles give their counts back; a node still named stays.
    pub(super) fn forget(
        &mut self,
        process: ProcessId,
        nodes: BTreeMap<u64, NodeId>,
        handles: Handles,
    ) {
        for id in nodes.into_values() {
            let Some(node) = self.nodes.get_mut(&id) else {
                continue;
            };
            // The oneway calls that waited their turn for it are over, with nobody to tell.
            for call in std::mem::take(&mut node.oneway_waiting) {
                self.calls.remove(&call);
            }
            if node.refs.is_empty() {
                self.nodes.remove(&id);
                continue;
            }
            node.oneway_busy = false;
            node.queued = None;
            node.owner = None;
            node.local_strong = 0;
            node.local_weak = 0;
            // `binder_node_release`: each process that asked to be told of this is told.
            for holder in node.refs.clone() {
                let handles = self.processes.get(&holder).map(|state| &state.handles);
                let held = handles.and_then(|handles| handles.get(*handles.by_node.get(&id)?));
                if let Some(death) = held.and_then(|held| held.death) {
                    self.queue_death(death);
                }
            }
        }
        for held in handles.by_handle.into_values() {
            self.drop_ref(process, held);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{frames_to, name, Got, Net, Parcel, To, FLAGS};
    use super::super::Entry;
    use super::*;
    use crate::wire::ToBroker;

    impl<D> Broker<D> {
        pub(in crate::broker) fn context_manager_process(&self) -> ProcessId {
            let manager = self.context_manager.and_then(|id| self.owner(id));
            manager.expect("a context manager")
        }

        /// The counts agree with what they count. Every step of every test ends here.
        pub(in crate::broker) fn check(&self) {
            self.check_deaths();
            for (process, state) in &self.processes {
                let handles = &state.handles;
                for (handle, held) in &handles.by_handle {
                    assert!(
                        held.strong > 0 || held.weak > 0,
                        "{process:?} keeps handle {handle} with no count"
                    );
                    assert_eq!(handles.by_node.get(&held.node), Some(handle));
                    let node = self.nodes.get(&held.node).expect("a handle's node");
                    assert!(node.refs.contains(process));
                }
                assert_eq!(handles.by_node.len(), handles.by_handle.len());
                // The lowest free number is given next: each one below `next` is used or free.
                let used = handles.by_handle.keys().filter(|handle| **handle != 0);
                let mut numbers: Vec<u32> = used.chain(&handles.free).copied().collect();
                numbers.sort_unstable();
                let all: Vec<u32> = (1..handles.next.max(1)).collect();
                assert_eq!(numbers, all, "{process:?}");
                for (ptr, id) in &state.nodes {
                    let node = self.nodes.get(id).expect("a process's node");
                    assert_eq!((node.owner, node.name.ptr), (Some(*process), *ptr));
                }
                // The room taken is that of the parcels delivered and of those on their way.
                let coming = self.calls.values().filter(|call| call.to == *process);
                let coming = coming.filter_map(|call| call.held.as_ref());
                let (mut used, mut oneway) = (0, 0);
                for parcel in state.buffers.values().chain(coming) {
                    used += parcel.size;
                    oneway += if parcel.oneway { parcel.size } else { 0 };
                }
                assert_eq!(
                    (state.used, state.used_oneway),
                    (used, oneway),
                    "{process:?}"
                );
                let limit = state.receive_limit as usize;
                assert!(used <= limit && oneway <= limit / 2, "{process:?}");
                assert!(state.requested <= 1, "{process:?}");
            }
            let manager = self.context_manager;
            assert!(manager.is_none_or(|id| self.owner(id).is_some()));
            for (id, node) in &self.nodes {
                let holders = self.processes.iter().filter_map(|(process, state)| {
                    let handle = state.handles.by_node.get(id)?;
                    Some((*process, state.handles.by_handle.get(handle)?))
                });
                let holders: Vec<_> = holders.collect();
                let named: BTreeSet<ProcessId> =
                    holders.iter().map(|(process, _)| *process).collect();
                assert_eq!(node.refs, named, "{id:?}");
                let strong = holders.iter().filter(|(_, held)| held.strong > 0).count();
                assert_eq!(node.internal_strong as usize, strong, "{id:?}");
                assert!(
                    !node.refs.is_empty()
                        || node.local_strong > 0
                        || node.local_weak > 0
                        || node.has_strong
                        || node.has_weak,
                    "{id:?} is kept for nothing"
                );
                let Some(owner) = node.owner else {
                    assert_eq!(
                        (node.local_strong, node.local_weak, node.queued),
                        (0, 0, None)
                    );
                    assert!(!node.oneway_busy && node.oneway_waiting.is_empty());
                    continue;
                };
                let state = self.processes.get(&owner).expect("a node's owner");
                assert_eq!(state.nodes.get(&node.name.ptr), Some(id));
                // Local holds: the manager's place, a done not in, parcels delivered or due.
                let waiting = self.calls.values().filter(|call| call.to == owner);
                let parcels = state
                    .buffers
                    .values()
                    .chain(waiting.filter_map(|call| call.held.as_ref()));
                let (mut strong, mut weak) = (0, 0);
                for parcel in parcels {
                    strong += u32::from(parcel.target == Some(*id));
                    for held in &parcel.held {
                        match held {
                            Held::Local { node, strong: true } if node == id => strong += 1,
                            Held::Local {
                                node,
                                strong: false,
                            } if node == id => weak += 1,
                            _ => {}
                        }
                    }
                }
                // One oneway call for a node is out at a time: delivered, or next in the queue.
                let ours = |parcel: &&Buffer| parcel.oneway && parcel.target == Some(*id);
                let queued = state.todo.iter().filter_map(|work| match work {
                    Work::Call(call) => self.calls.get(call)?.held.as_ref(),
                    Work::Node { .. } | Work::Death(_) => None,
                });
                let out = state.buffers.values().filter(ours).count() + queued.filter(ours).count();
                assert_eq!(usize::from(node.oneway_busy), out, "{id:?}");
                assert!(node.oneway_busy || node.oneway_waiting.is_empty(), "{id:?}");
                let known =
                    |call: &u64| self.calls.get(call).is_some_and(|call| call.from.is_none());
                assert!(node.oneway_waiting.iter().all(known), "{id:?}");
                let place = u32::from(manager == Some(*id));
                assert_eq!(
                    node.local_strong,
                    strong + place + u32::from(node.pending_strong),
                    "{id:?}"
                );
                assert_eq!(
                    node.local_weak,
                    weak + place + u32::from(node.pending_weak),
                    "{id:?}"
                );
            }
        }
    }

    /// A manager with a thread, and a server and a client with one each.
    struct World {
        net: Net,
        /// The manager's thread.
        hub: ThreadId,
        server: ProcessId,
        serving: ThreadId,
        client: ProcessId,
        caller: ThreadId,
    }

    fn world() -> World {
        let mut net = Net::default();
        let (_manager, hub) = net.manager();
        let server = net.join(20, 1020, false);
        let client = net.join(30, 1030, false);
        let (serving, caller) = (net.thread(server), net.thread(client));
        World {
            net,
            hub,
            server,
            serving,
            client,
            caller,
        }
    }

    impl World {
        fn node(&self, ptr: u64) -> Option<&NodeState> {
            let id = self.net.broker.node_of(self.server, ptr)?;
            self.net.broker.nodes.get(&id)
        }

        /// The strong and weak counts of a handle, if the process has it.
        fn counts(&self, process: ProcessId, handle: u32) -> Option<(u32, u32)> {
            let held = self.net.broker.processes[&process].handles.get(handle)?;
            Some((held.strong, held.weak))
        }
    }

    /// A first-sent local object: a handle with its flags, and the sender told before its complete.
    #[test]
    fn a_local_object_becomes_a_handle_and_its_owner_is_told_first() {
        let mut w = world();
        w.net.wait(w.hub);
        let parcel = Parcel::default()
            .bytes(b"head")
            .binder(0x100)
            .bytes(b"tail");
        let delivered = w.net.call_with(w.serving, 0, 7, &parcel);
        let call = frames_to(&delivered, w.hub).pop().expect("a call");
        assert_eq!(delivered.len(), 1, "nothing goes to the sender yet");
        assert_eq!(
            call.objects(),
            [Object::Handle {
                strong: true,
                handle: 1
            }]
        );
        let Got::Call { data, offsets, .. } = &call else {
            panic!("{call:?}");
        };
        assert_eq!(offsets, &[4]);
        let expected = Parcel::default().bytes(b"head").handle(1).bytes(b"tail");
        assert_eq!(data, &expected.data, "the flags stay, the names go");
        assert_eq!(data[8..12], FLAGS.to_le_bytes());

        let answered = w.net.reply(w.hub, b"");
        let frames = frames_to(&answered, w.serving);
        assert!(
            matches!(
                frames[..],
                [Got::IncRefs(weak), Got::Acquire(strong), Got::Complete, Got::Reply { .. }]
                    if weak == name(0x100) && strong == name(0x100)
            ),
            "{frames:?}"
        );
        // Held by the parcel alone, for as long as the manager has not returned it.
        assert_eq!(
            w.counts(w.net.broker.context_manager_process(), 1),
            Some((1, 0))
        );
    }

    #[test]
    fn a_handle_is_the_same_for_the_same_object_and_the_lowest_free_for_a_new_one() {
        let mut w = world();
        let manager = w.net.broker.context_manager_process();
        w.net.wait(w.hub);
        let parcel = Parcel::default()
            .binder(0x100)
            .binder(0x200)
            .binder(0x100)
            .binder(0x300);
        let delivered = w.net.call_with(w.serving, 0, 1, &parcel);
        let call = frames_to(&delivered, w.hub).pop().expect("a call");
        let handles: Vec<u32> = call
            .objects()
            .iter()
            .map(|object| match object {
                Object::Handle { handle, .. } => *handle,
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(handles, [1, 2, 1, 3]);
        assert_eq!(
            w.counts(manager, 1),
            Some((2, 0)),
            "one count for each time delivered"
        );

        // The manager keeps 1; 2 and 3 go with the parcel, and are given again lowest first.
        w.net.send(w.hub, ToBroker::Acquire(1));
        w.net.send(w.hub, ToBroker::FreeBuffer(call.buffer()));
        assert_eq!(w.counts(manager, 1), Some((1, 0)));
        assert_eq!((w.counts(manager, 2), w.counts(manager, 3)), (None, None));
        let answered = w.net.reply(w.hub, b"");
        w.net.absorb(&answered);

        w.net.wait(w.hub);
        let parcel = Parcel::default().binder(0x400).binder(0x500).binder(0x600);
        let delivered = w.net.call_with(w.serving, 0, 1, &parcel);
        let call = frames_to(&delivered, w.hub).pop().expect("a call");
        assert!(
            matches!(
                call.objects()[..],
                [
                    Object::Handle { handle: 2, .. },
                    Object::Handle { handle: 3, .. },
                    Object::Handle { handle: 4, .. }
                ]
            ),
            "{:?}",
            call.objects()
        );
    }

    /// A handle is the third process's handle for the same object, and at its owner the object.
    #[test]
    fn a_handle_becomes_the_receivers_handle_or_at_its_owner_the_object_again() {
        let mut w = world();
        let handle = w.net.introduce(w.hub, w.serving, 0x100, w.caller);
        assert_eq!(handle, 1);
        assert_eq!(w.counts(w.client, handle), Some((1, 0)));
        let node = w.node(0x100).expect("the node");
        assert_eq!(
            (node.internal_strong, node.refs.len()),
            (2, 2),
            "the manager and the client"
        );

        // To its owner, among other bytes: the two names again, and nothing counted as a handle.
        w.net.wait(w.serving);
        let weak = Object::Handle {
            strong: false,
            handle,
        };
        let parcel = Parcel::default()
            .handle(handle)
            .bytes(b"between")
            .bytes(b"!")
            .object(weak);
        let delivered = w.net.call_with(w.caller, handle, 9, &parcel);
        let call = frames_to(&delivered, w.serving).pop().expect("a call");
        assert_eq!(
            call.objects(),
            [
                Object::Binder {
                    strong: true,
                    name: name(0x100)
                },
                Object::Binder {
                    strong: false,
                    name: name(0x100)
                },
            ]
        );
        assert!(matches!(call, Got::Call { target, .. } if target == name(0x100)));
        assert!(w.net.broker.processes[&w.server]
            .handles
            .by_handle
            .is_empty());
        // The call and the strong object hold it strongly, the weak one weakly.
        let node = w.node(0x100).expect("the node");
        assert_eq!((node.local_strong, node.local_weak), (2, 1));
        w.net.send(w.serving, ToBroker::FreeBuffer(call.buffer()));
        let node = w.node(0x100).expect("the node");
        assert_eq!((node.local_strong, node.local_weak), (0, 0));
    }

    /// The owner is told when the last holder goes, but not before it acknowledged the hold.
    #[test]
    fn the_owner_is_told_when_the_last_reference_goes() {
        let mut w = world();
        let manager = w.net.broker.context_manager_process();
        w.net.wait(w.hub);
        let delivered = w
            .net
            .call_with(w.serving, 0, 1, &Parcel::default().binder(0x100));
        let call = frames_to(&delivered, w.hub).pop().expect("a call");
        w.net.send(w.hub, ToBroker::IncRefs(1));
        w.net.send(w.hub, ToBroker::Acquire(1));
        w.net.send(w.hub, ToBroker::FreeBuffer(call.buffer()));
        assert_eq!(w.counts(manager, 1), Some((1, 1)));
        let answered = w.net.reply(w.hub, b"");
        let told = frames_to(&answered, w.serving);
        assert!(matches!(told[..2], [Got::IncRefs(_), Got::Acquire(_)]));

        // Unacknowledged, the strong count it was asked to take still stands: nothing to tell.
        w.net
            .send(w.serving, ToBroker::FreeBuffer(told[3].buffer()));
        assert_eq!(w.net.wait(w.serving), []);
        assert_eq!(w.net.send(w.hub, ToBroker::Release(1)), []);
        assert_eq!(w.counts(manager, 1), Some((0, 1)));
        // With the acknowledgement the last strong hold goes.
        assert_eq!(
            w.net.send(w.serving, ToBroker::AcquireDone(name(0x100))),
            [(To::Thread(w.serving), vec![Got::Release(name(0x100))])]
        );
        assert_eq!(
            w.net.send(w.serving, ToBroker::IncRefsDone(name(0x100))),
            []
        );
        assert!(w.node(0x100).is_some(), "the weak handle still names it");

        // The server reads again; the last weak count goes and so does the node.
        w.net.wait(w.serving);
        assert_eq!(
            w.net.send(w.hub, ToBroker::DecRefs(1)),
            [(To::Thread(w.serving), vec![Got::DecRefs(name(0x100))])]
        );
        assert_eq!(w.counts(manager, 1), None);
        assert!(w.node(0x100).is_none());
        assert!(w.net.broker.processes[&w.server].nodes.is_empty());
    }

    /// Unread, one entry for a node however often it changed, read in order up to the first call.
    #[test]
    fn what_an_owner_is_told_waits_in_order_with_its_calls() {
        let mut w = world();
        let handle = w.net.introduce(w.hub, w.serving, 0x100, w.caller);
        let other = w.net.introduce(w.hub, w.serving, 0x200, w.caller);
        let manager = w.net.broker.context_manager_process();
        let kept: Vec<u32> = w.net.broker.processes[&manager]
            .handles
            .by_handle
            .keys()
            .copied()
            .collect();
        assert_eq!(kept, [1, 2]);

        // Nobody of the server reads. Both lose their strong holders; then a call arrives.
        for held in kept {
            w.net.send(w.hub, ToBroker::Release(held));
        }
        assert_eq!(w.net.send(w.caller, ToBroker::Release(handle)), []);
        w.net.send(w.caller, ToBroker::IncRefs(other));
        assert_eq!(w.net.send(w.caller, ToBroker::Release(other)), []);
        let queued = |w: &World| w.net.broker.processes[&w.server].todo.len();
        assert_eq!(queued(&w), 2);
        // The first is acquired again and released again: still one entry for it.
        let again = w.net.introduce(w.hub, w.serving, 0x100, w.caller);
        assert_eq!(again, handle, "the number was free again and is the lowest");
        let manager_handle = w.net.broker.processes[&manager]
            .handles
            .by_handle
            .keys()
            .next()
            .copied();
        w.net.send(
            w.hub,
            ToBroker::Release(manager_handle.expect("the manager's handle")),
        );
        assert_eq!(w.net.call(w.caller, again, 5, b""), []);
        w.net.send(w.caller, ToBroker::Release(again));
        assert_eq!(queued(&w), 3, "two nodes and a call");

        // The second keeps a weak handle: released only. The first is held by the call on its way.
        let read = w.net.wait(w.serving);
        assert_eq!(read.len(), 2, "{read:?}");
        assert_eq!(
            read[0],
            (To::Thread(w.serving), vec![Got::Release(name(0x200))])
        );
        assert!(
            matches!(read[1].1[..], [Got::Call { code: 5, target, .. }] if target == name(0x100))
        );
        assert_eq!(queued(&w), 0);

        // The call's parcel returned, the first has nothing left.
        let buffer = read[1].1[0].buffer();
        w.net.reply(w.serving, b"");
        w.net.wait(w.serving);
        assert_eq!(
            w.net.send(w.serving, ToBroker::FreeBuffer(buffer)),
            [(
                To::Thread(w.serving),
                vec![Got::Release(name(0x100)), Got::DecRefs(name(0x100))]
            )]
        );
        assert!(w.node(0x100).is_none());
        assert!(w.node(0x200).is_some());
    }

    /// `BC_ACQUIRE` and `BC_RELEASE` need a strongly held handle, 0 apart; the rest is passed over.
    #[test]
    fn a_count_needs_a_handle_that_has_it() {
        let mut w = world();
        let manager = w.net.broker.context_manager_process();
        // Handle 0: there for the asking, strongly too, and gone with its last count.
        assert_eq!(w.counts(w.client, 0), None);
        w.net.send(w.caller, ToBroker::IncRefs(0));
        w.net.send(w.caller, ToBroker::Acquire(0));
        w.net.send(w.caller, ToBroker::Acquire(0));
        assert_eq!(w.counts(w.client, 0), Some((2, 1)));
        assert_eq!(
            w.net.ask(manager, ToBroker::NodeInfoForRef { handle: 0 }),
            [Got::NodeInfo(-EINVAL, 0, 0)]
        );
        // Not for the manager itself.
        w.net.send(w.hub, ToBroker::Acquire(0));
        assert_eq!(w.counts(manager, 0), None);
        for frame in [
            ToBroker::Release(0),
            ToBroker::Release(0),
            ToBroker::Release(0),
            ToBroker::DecRefs(0),
        ] {
            w.net.send(w.caller, frame);
        }
        assert_eq!(
            w.counts(w.client, 0),
            None,
            "the third release had nothing to give back"
        );
        w.net.send(w.caller, ToBroker::Release(0));
        w.net.send(w.caller, ToBroker::DecRefs(0));

        // A handle held weakly only: no strong count is taken on it, and no call goes through it.
        w.net.wait(w.hub);
        let weak = Object::Binder {
            strong: false,
            name: name(0x100),
        };
        let delivered = w
            .net
            .call_with(w.serving, 0, 1, &Parcel::default().object(weak));
        let call = frames_to(&delivered, w.hub).pop().expect("a call");
        assert_eq!(
            call.objects(),
            [Object::Handle {
                strong: false,
                handle: 1
            }]
        );
        w.net.send(w.hub, ToBroker::Acquire(1));
        assert_eq!(w.counts(manager, 1), Some((0, 1)));
        w.net.send(w.hub, ToBroker::Release(1));
        assert_eq!(w.counts(manager, 1), Some((0, 1)));
        let hub_calls = w.net.reply(w.hub, b"");
        assert!(matches!(
            frames_to(&hub_calls, w.serving)[..],
            [Got::IncRefs(_), Got::Complete, Got::Reply { .. }]
        ));
        assert_eq!(
            w.net.call(w.hub, 1, 1, b""),
            [(To::Thread(w.hub), vec![Got::Failed])]
        );
        // Nor does it go on as a strong handle.
        w.net.wait(w.hub);
        w.net.call(w.caller, 0, 2, b"");
        assert_eq!(
            w.net.reply_with(w.hub, &Parcel::default().handle(1)),
            [
                (To::Thread(w.hub), vec![Got::Complete]),
                (To::Thread(w.caller), vec![Got::Complete, Got::Failed])
            ]
        );
        // Counts on handles nobody has, and acknowledgements nobody asked for.
        w.net.send(w.caller, ToBroker::Acquire(77));
        w.net.send(w.caller, ToBroker::DecRefs(77));
        w.net.send(w.caller, ToBroker::AcquireDone(name(0x900)));
        w.net.send(w.serving, ToBroker::AcquireDone(name(0x100)));
        let wrong = Node {
            ptr: 0x100,
            cookie: 0,
        };
        w.net.send(w.serving, ToBroker::IncRefsDone(wrong));
        assert!(
            w.node(0x100).expect("the node").pending_weak,
            "the cookie was not the node's"
        );
        w.net.send(w.serving, ToBroker::IncRefsDone(name(0x100)));
        assert!(!w.node(0x100).expect("the node").pending_weak);
        w.net.send(w.serving, ToBroker::IncRefsDone(name(0x100)));
    }

    /// An object that cannot be made the receiver's fails the call and gives back what was taken.
    #[test]
    fn a_parcel_that_does_not_translate_fails_and_leaves_nothing() {
        let mut w = world();
        let manager = w.net.broker.context_manager_process();
        let handle = w.net.introduce(w.hub, w.serving, 0x100, w.caller);
        // Handle 0, held weakly only.
        w.net.send(w.caller, ToBroker::IncRefs(0));
        w.net.wait(w.hub);
        let before = (w.net.broker.nodes.len(), w.counts(manager, 1));
        let first = Parcel::default().binder(0x700).handle(handle);
        // Both objects are whole and known; only their order is wrong.
        let mut reversed = first.clone();
        reversed.offsets.rotate_left(8);
        let cases = [
            ("an object listed twice", first.clone().offset_at(24)),
            ("objects listed out of order", reversed),
            ("a handle the sender has not", first.clone().handle(55)),
            (
                "a handle held weakly, sent as strong",
                first.clone().handle(0),
            ),
            (
                "a second name for a known object",
                first.clone().object(Object::Binder {
                    strong: true,
                    name: Node {
                        ptr: 0x700,
                        cookie: 1,
                    },
                }),
            ),
            (
                "an unknown type",
                first.clone().bytes(&object::tests::unknown()).offset_at(48),
            ),
            ("an offset past the end", first.clone().offset_at(1 << 40)),
            (
                "an offset that is not a multiple of 4",
                first.clone().bytes(&[0; 30]).offset_at(50),
            ),
        ];
        for (what, parcel) in cases {
            assert_eq!(
                w.net.call_with(w.caller, 0, 1, &parcel),
                [(To::Thread(w.caller), vec![Got::Failed])],
                "{what}"
            );
            assert_eq!(
                (w.net.broker.nodes.len(), w.counts(manager, 1)),
                before,
                "{what}"
            );
            assert!(w.net.broker.processes[&w.client].nodes.is_empty(), "{what}");
        }
        w.net.assert_at_rest();
        // The same in a reply: the replier's reply was taken, the caller's call failed.
        w.net.call(w.caller, 0, 2, b"");
        assert_eq!(
            w.net
                .reply_with(w.hub, &Parcel::default().binder(0x900).handle(55)),
            [
                (To::Thread(w.hub), vec![Got::Complete]),
                (To::Thread(w.caller), vec![Got::Complete, Got::Failed])
            ]
        );
        assert_eq!(w.net.broker.nodes.len(), before.0);
        w.net.assert_at_rest();
    }

    /// A reply carries objects as a call does; the replier is told of them before its complete.
    #[test]
    fn a_reply_carries_objects_too() {
        let mut w = world();
        let handle = w.net.introduce(w.hub, w.serving, 0x100, w.caller);
        w.net.wait(w.serving);
        w.net.call(w.caller, handle, 1, b"");
        let answered = w
            .net
            .reply_with(w.serving, &Parcel::default().binder(0x200));
        assert_eq!(
            frames_to(&answered, w.serving),
            [
                Got::IncRefs(name(0x200)),
                Got::Acquire(name(0x200)),
                Got::Complete
            ],
            "told of the object while it still holds the reply, and then that the reply was taken"
        );
        let reply = frames_to(&answered, w.caller).pop().expect("a reply");
        assert_eq!(
            reply.objects(),
            [Object::Handle {
                strong: true,
                handle: 2
            }]
        );
        assert_eq!(w.counts(w.client, 2), Some((1, 0)));
        // Returned without a count of the client's own: the handle goes.
        w.net.absorb(&answered);
        assert_eq!(w.counts(w.client, 2), None);
    }

    /// A process that ends gives back what it held; what it owned stays while named, and is dead.
    #[test]
    fn a_process_that_ends_gives_back_its_handles_and_leaves_its_objects_ownerless() {
        let mut w = world();
        let manager = w.net.broker.context_manager_process();
        let handle = w.net.introduce(w.hub, w.serving, 0x100, w.caller);
        w.net.send(w.hub, ToBroker::Release(1));
        assert_eq!(w.counts(manager, 1), None);
        w.net.wait(w.serving);
        // The client was the last holder.
        assert_eq!(
            w.net.close_process(w.client),
            [
                (To::Closed(w.caller), vec![]),
                (
                    To::Thread(w.serving),
                    vec![Got::Release(name(0x100)), Got::DecRefs(name(0x100))]
                )
            ]
        );
        assert!(w.node(0x100).is_none());
        assert_eq!(handle, 1);

        // The other way round: the owner ends while a handle names its object.
        let client = w.net.join(31, 1031, false);
        let caller = w.net.thread(client);
        let handle = w.net.introduce(w.hub, w.serving, 0x100, caller);
        w.net.send(w.hub, ToBroker::Release(1));
        let id = w.net.broker.node_of(w.server, 0x100).expect("the node");
        // A call is on its way to the object, and holds it, when its owner ends.
        assert_eq!(w.net.call(caller, handle, 7, b""), []);
        assert_eq!(
            w.net.close_process(w.server),
            [
                (To::Closed(w.serving), vec![]),
                (To::Thread(caller), vec![Got::Complete, Got::Dead])
            ]
        );
        assert_eq!(w.net.broker.nodes[&id].owner, None);
        assert_eq!(
            w.net.call(caller, handle, 1, b""),
            [(To::Thread(caller), vec![Got::Dead])]
        );
        // It can still be handed on, and is forgotten with its last handle.
        w.net.wait(w.hub);
        let delivered = w
            .net
            .call_with(caller, 0, 3, &Parcel::default().handle(handle));
        let call = frames_to(&delivered, w.hub).pop().expect("a call");
        assert_eq!(
            call.objects(),
            [Object::Handle {
                strong: true,
                handle: 1
            }]
        );
        w.net.send(w.hub, ToBroker::FreeBuffer(call.buffer()));
        w.net.send(caller, ToBroker::Release(handle));
        assert!(!w.net.broker.nodes.contains_key(&id));
    }

    /// As the driver drops a thread's queue: the owner is told neither of the hold nor of its end.
    #[test]
    fn what_a_thread_was_owed_goes_with_the_thread() {
        let mut w = world();
        w.net.wait(w.hub);
        let delivered = w
            .net
            .call_with(w.serving, 0, 1, &Parcel::default().binder(0x100));
        let call = frames_to(&delivered, w.hub).pop().expect("a call");
        w.net.send(w.hub, ToBroker::Acquire(1));
        w.net.send(w.hub, ToBroker::FreeBuffer(call.buffer()));
        assert_eq!(w.net.close_thread(w.serving), []);
        let node = w.node(0x100).expect("the node");
        assert_eq!((node.has_strong, node.queued), (false, None));
        assert_eq!(w.net.reply(w.hub, b""), []);

        let again = w.net.thread(w.server);
        w.net.wait(again);
        assert_eq!(w.net.send(w.hub, ToBroker::Release(1)), []);
        assert!(w.node(0x100).is_none());
    }

    /// The counts the manager may ask for: the node's strong holders and its local weak count.
    #[test]
    fn the_manager_reads_the_counts_of_a_node_it_holds() {
        let mut w = world();
        let manager = w.net.broker.context_manager_process();
        let handle = w.net.introduce(w.hub, w.serving, 0x100, w.caller);
        // The manager's handle and the client's.
        assert_eq!(
            w.net.ask(manager, ToBroker::NodeInfoForRef { handle: 1 }),
            [Got::NodeInfo(0, 2, 0)]
        );
        w.net.send(w.caller, ToBroker::Release(handle));
        assert_eq!(
            w.net.ask(manager, ToBroker::NodeInfoForRef { handle: 1 }),
            [Got::NodeInfo(0, 1, 0)]
        );
        assert_eq!(
            w.net.ask(manager, ToBroker::NodeInfoForRef { handle: 9 }),
            [Got::NodeInfo(-EINVAL, 0, 0)]
        );
        assert_eq!(
            w.net.ask(w.client, ToBroker::NodeInfoForRef { handle: 1 }),
            [Got::NodeInfo(-EPERM, 0, 0)]
        );
    }

    /// `binder_inc_node_nilocked`'s refusal, which its callers' checks keep frames from: direct.
    #[test]
    fn a_first_strong_hold_with_nobody_to_tell_needs_a_strong_holder() {
        let mut w = world();
        w.net.wait(w.hub);
        let weak = Object::Binder {
            strong: false,
            name: name(0x100),
        };
        w.net
            .call_with(w.serving, 0, 1, &Parcel::default().object(weak));
        let id = w.net.broker.node_of(w.server, 0x100).expect("the node");
        assert!(!w.net.broker.inc_node(id, true, true, None));
        assert_eq!(w.net.broker.nodes[&id].internal_strong, 0);
        // The context manager's node is held for everybody from the start.
        let manager = w.net.broker.context_manager.expect("a manager");
        assert!(w.net.broker.inc_node(manager, true, true, None));
        w.net.broker.dec_node(manager, true, true);
        w.net.broker.check();
    }

    /// No rule fails an undelivered call while its target lives: by hand, its holds go back.
    #[test]
    fn a_call_that_fails_undelivered_gives_back_what_its_parcel_held() {
        let mut w = world();
        let handle = w.net.introduce(w.hub, w.serving, 0x100, w.caller);
        // Nobody of the server reads: the call waits, holding its target and the object in it.
        let parcel = Parcel::default().handle(handle);
        assert_eq!(w.net.call_with(w.caller, handle, 1, &parcel), []);
        assert_eq!(w.node(0x100).expect("the node").local_strong, 2);
        let call = *w.net.broker.calls.keys().next().expect("the call");
        let mut out = Vec::new();
        w.net.broker.fail(&mut out, call, FromBroker::DeadReply);
        assert_eq!(
            w.net.seen(out),
            [(To::Thread(w.caller), vec![Got::Complete, Got::Dead])]
        );
        assert_eq!(w.node(0x100).expect("the node").local_strong, 0);
        // The queue's entry for it is passed over when a thread reads.
        assert_eq!(w.net.wait(w.serving), []);
    }

    /// A parcel too large for its receiver counts its offsets too.
    #[test]
    fn the_offsets_count_towards_the_receive_limit() {
        let mut w = world();
        w.net.wait(w.hub);
        let fits = Parcel::default()
            .bytes(&vec![0u8; (1 << 20) - 24 - 8])
            .binder(0x100);
        let delivered = w.net.call_with(w.caller, 0, 1, &fits);
        let call = frames_to(&delivered, w.hub).pop().expect("a call");
        w.net.send(w.hub, ToBroker::FreeBuffer(call.buffer()));
        let over = Parcel::default()
            .bytes(&vec![0u8; (1 << 20) - 24 - 4])
            .binder(0x200);
        assert_eq!(
            w.net.call_with(w.serving, 0, 1, &over),
            [(To::Thread(w.serving), vec![Got::Failed])]
        );
    }

    /// Frames in any order from processes that come and go: no panic, and the counts always agree.
    #[test]
    fn the_counts_hold_under_frames_in_any_order() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move |below: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % below
        };
        for _round in 0..40 {
            let mut net = Net::default();
            let (manager, hub) = net.manager();
            let allow = ToBroker::SetMaxThreads(3);
            let allowed = net.broker.process_frame(manager, allow, &mut Vec::new());
            assert_eq!(allowed, Ok(None));
            let mut processes = vec![manager];
            let mut threads = vec![hub];
            let mut buffers: Vec<(ThreadId, u64)> = Vec::new();
            let mut told: Vec<(ThreadId, Got)> = Vec::new();
            for _step in 0..400 {
                let thread = threads[next(threads.len() as u64) as usize];
                let handle = next(5) as u32;
                let mut parcel = Parcel::default();
                for _ in 0..next(4) {
                    parcel = match next(6) {
                        0 => parcel.binder(0x100 * (1 + next(3))),
                        1 => parcel.object(Object::Binder {
                            strong: false,
                            name: name(0x100 * (1 + next(3))),
                        }),
                        2 => parcel.handle(next(5) as u32),
                        3 => parcel.object(Object::Handle {
                            strong: false,
                            handle: next(5) as u32,
                        }),
                        4 if next(2) == 0 => parcel.fd().accepting(),
                        4 => parcel.bytes(&[0; 8]),
                        _ => parcel.binder(0x100).offset_at(next(64)),
                    };
                }
                let got = match next(16) {
                    0 if processes.len() < 5 => {
                        let process = net.join(100 + processes.len() as i32, 1000, false);
                        processes.push(process);
                        threads.push(net.thread(process));
                        continue;
                    }
                    1 if threads.len() < 12 => {
                        let process = processes[next(processes.len() as u64) as usize];
                        if net.broker.processes.contains_key(&process) {
                            threads.push(net.thread(process));
                        }
                        continue;
                    }
                    2 if next(8) == 0 && threads.len() > 2 => {
                        threads.retain(|other| *other != thread);
                        net.close_thread(thread)
                    }
                    3 if next(12) == 0 && processes.len() > 2 => {
                        let process =
                            processes.remove(1 + next(processes.len() as u64 - 1) as usize);
                        let closed = net.close_process(process);
                        threads.retain(|thread| net.broker.threads.contains_key(thread));
                        closed
                    }
                    4 | 5 => net.wait(thread),
                    6..=8 if next(3) == 0 => net.call_with(thread, handle, 1, &parcel.oneway()),
                    6..=8 => net.call_with(thread, handle, 1, &parcel),
                    9 | 10 => net.reply_with(thread, &parcel),
                    11 if !buffers.is_empty() => {
                        let (owner, buffer) =
                            buffers.swap_remove(next(buffers.len() as u64) as usize);
                        match net.broker.threads.contains_key(&owner) {
                            true => net.send(owner, ToBroker::FreeBuffer(buffer)),
                            false => continue,
                        }
                    }
                    12 if !told.is_empty() => {
                        let (owner, frame) = told.swap_remove(next(told.len() as u64) as usize);
                        if net.broker.threads.contains_key(&owner) {
                            net.absorb(&[(To::Thread(owner), vec![frame])]);
                        }
                        continue;
                    }
                    13 => net.send(
                        thread,
                        [ToBroker::IncRefs(handle), ToBroker::Acquire(handle)][next(2) as usize],
                    ),
                    14 => net.send(
                        thread,
                        [ToBroker::DecRefs(handle), ToBroker::Release(handle)][next(2) as usize],
                    ),
                    _ => {
                        let cookie = next(3);
                        let frame = match next(6) {
                            0 | 1 => ToBroker::RequestDeathNotification { handle, cookie },
                            2 => ToBroker::ClearDeathNotification { handle, cookie },
                            3 => ToBroker::DeadBinderDone { cookie },
                            4 => {
                                [ToBroker::EnterLooper, ToBroker::RegisterLooper][next(2) as usize]
                            }
                            _ => ToBroker::FreeBuffer(next(2000)),
                        };
                        net.send(thread, frame)
                    }
                };
                for (to, frames) in got {
                    let To::Thread(to) = to else { continue };
                    for frame in frames {
                        match frame {
                            Got::Call { buffer, .. } | Got::Reply { buffer, .. } => {
                                buffers.push((to, buffer))
                            }
                            Got::IncRefs(_) | Got::Acquire(_) => told.push((to, frame)),
                            _ => {}
                        }
                    }
                }
            }
            // All but the manager end, and it gives back all it has: only its own object is left.
            for process in processes.split_off(1) {
                net.close_process(process);
            }
            assert_eq!(net.broker.processes.len(), 1);
            let fresh = net.thread(manager);
            loop {
                let state = &net.broker.processes[&manager];
                let mut frames: Vec<ToBroker<'_>> = Vec::new();
                frames.extend(
                    state
                        .buffers
                        .keys()
                        .map(|buffer| ToBroker::FreeBuffer(*buffer)),
                );
                for (handle, held) in &state.handles.by_handle {
                    frames.extend((0..held.strong).map(|_| ToBroker::Release(*handle)));
                    frames.extend((0..held.weak).map(|_| ToBroker::DecRefs(*handle)));
                }
                for told in &state.delivered {
                    let cookie = net.broker.deaths[told].cookie;
                    frames.push(ToBroker::DeadBinderDone { cookie });
                }
                for node in net.broker.nodes.values() {
                    frames.extend(
                        node.pending_weak
                            .then_some(ToBroker::IncRefsDone(node.name)),
                    );
                    frames.extend(
                        node.pending_strong
                            .then_some(ToBroker::AcquireDone(node.name)),
                    );
                }
                // Each manager thread answers what it handles: a call with no caller ends there.
                let handles_one = |thread: &&ThreadId| {
                    let top = net.broker.threads[*thread].stack.last();
                    matches!(top, Some(Entry::Handling(_)))
                };
                let busy: Vec<ThreadId> =
                    state.threads.iter().filter(handles_one).copied().collect();
                let quiet = frames.is_empty() && busy.is_empty();
                for frame in frames {
                    net.send(fresh, frame);
                }
                for thread in busy {
                    net.reply(thread, b"");
                }
                if net.wait(fresh).is_empty() && quiet {
                    break;
                }
            }
            let stacks: Vec<_> = net
                .broker
                .threads
                .values()
                .map(|state| &state.stack)
                .collect();
            assert!(
                net.broker.calls.is_empty(),
                "calls left, with stacks {stacks:?}"
            );
            let left: Vec<_> = net.broker.nodes.values().map(|node| node.name).collect();
            assert_eq!(
                left,
                [Node { ptr: 0, cookie: 0 }],
                "only the manager's own node"
            );
            assert!(net.broker.deaths.is_empty(), "requests left");
        }
    }
}
