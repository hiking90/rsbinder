// Copyright 2026 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The publisher's list of subscriptions, and the death links both ends hold.

use std::os::fd::{AsFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use rsbinder::{DeathLink, DeathRecipient, SIBinder, Strong, WIBinder};

use crate::aidl::ISubscription::ISubscription;
use crate::backpressure::Readers;
use crate::layout::{seen_field, ControlView, CLOSED, WAITING};
use crate::pool::{self, Pins};
use crate::trace::event;
use crate::wake::{send_wake, Sent};
use crate::{SubscriberInfo, Subscribers};

/// Link `recipient` to `binder`'s death, removed when the link drops; `None` for a binder of
/// this process, which has none.
pub(crate) fn link_death(
    binder: &SIBinder,
    recipient: impl DeathRecipient + 'static,
) -> rsbinder::Result<Option<DeathLink>> {
    if !binder.is_remote() {
        return Ok(None);
    }
    DeathLink::new(binder, Arc::new(recipient)).map(Some)
}

/// A remote binder for tests that links, and whose unlink is counted and panics.
#[cfg(test)]
pub(crate) struct PanickingUnlink(Arc<std::sync::atomic::AtomicUsize>);

#[cfg(test)]
impl PanickingUnlink {
    pub(crate) fn binder(unlinked: &Arc<std::sync::atomic::AtomicUsize>) -> SIBinder {
        SIBinder::new(Arc::new(Self(unlinked.clone()))).expect("binder")
    }
}

#[cfg(test)]
impl rsbinder::IBinder for PanickingUnlink {
    fn link_to_death(&self, _: Weak<dyn DeathRecipient>) -> rsbinder::Result<()> {
        Ok(())
    }
    fn unlink_to_death(&self, _: Weak<dyn DeathRecipient>) -> rsbinder::Result<()> {
        self.0.fetch_add(1, Ordering::SeqCst);
        panic!("the unlink panics");
    }
    fn ping_binder(&self) -> rsbinder::Result<()> {
        Ok(())
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn as_transactable(&self) -> Option<&dyn rsbinder::Transactable> {
        None
    }
    fn descriptor(&self) -> &str {
        "rsbinder.test.IRemote"
    }
    fn is_remote(&self) -> bool {
        true
    }
}

/// Sets a flag when the binder dies.
#[derive(Default)]
pub(crate) struct Dead(AtomicBool);

impl Dead {
    pub(crate) fn get(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

impl DeathRecipient for Dead {
    fn binder_died(&self, _: &WIBinder) {
        self.0.store(true, Ordering::Release);
    }
}

/// What a dead subscriber's link is taken out of.
pub(crate) trait Forget: Send + Sync {
    /// Remove the link whose flag is `dead`, if the list still holds it.
    fn forget(&self, dead: &Arc<Dead>);
}

/// The recipient on a subscriber's token: flags the link, then takes it out of the list.
pub(crate) struct Watch {
    dead: Arc<Dead>,
    list: Weak<dyn Forget>,
}

impl DeathRecipient for Watch {
    fn binder_died(&self, who: &WIBinder) {
        // First, so that a subscription being added sees it and is refused (plan 15 §5.1a).
        self.dead.binder_died(who);
        if let Some(list) = self.list.upgrade() {
            list.forget(&self.dead);
        }
    }
}

/// One subscription as the publisher holds it.
pub(crate) struct Link {
    control: ControlView,
    uid: u32,
    pid: i32,
    dead: Arc<Dead>,
    /// The `state` of the wait last woken: one wake per wait (§5.5); 0 once a commit sees no wait.
    woken: AtomicU32,
    /// The publisher's end of the socket pair of a subscription woken through it (§5.5a).
    socket: Option<OwnedFd>,
    /// The subscriber closed its end of the socket.
    hung_up: AtomicBool,
    /// Where the subscription started: no record before it is one the subscriber reads.
    start: AtomicU64,
    /// The publisher's number for it, from 1: given with `start` as the list takes it in.
    id: AtomicU64,
    /// The subscriber's token, told through when the subscription is taken out.
    subscription: Strong<dyn ISubscription>,
    /// Taken out by a wait for room (plan 15 §6.5): no longer waited for, its pin still kept.
    evicted: AtomicBool,
    /// Asked not to be waited for (`FLAG_UNWAITED`): from the start, as an evicted one is.
    unwaited: bool,
    _death: Option<DeathLink>,
}

/// How a link wants waking after a commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wanted {
    No,
    Futex,
    /// Its socket was sent a byte, or found closed.
    Sent,
}

impl Link {
    /// A subscription through `control` from `uid` and `pid`, woken by `socket` if any, gone with
    /// `token`, which is `subscription`; one no publish waits for if `unwaited`.
    pub(crate) fn new(
        control: ControlView,
        (uid, pid): (u32, i32),
        socket: Option<OwnedFd>,
        (token, subscription): (&SIBinder, Strong<dyn ISubscription>),
        list: Weak<dyn Forget>,
        unwaited: bool,
    ) -> rsbinder::Result<Self> {
        let dead = Arc::new(Dead::default());
        let watch = Watch {
            dead: dead.clone(),
            list,
        };
        Ok(Self {
            control,
            uid,
            pid,
            _death: link_death(token, watch)?,
            dead,
            // No `state` with `WAITING` raised is zero.
            woken: AtomicU32::new(0),
            socket,
            hung_up: AtomicBool::new(false),
            start: AtomicU64::new(0),
            id: AtomicU64::new(0),
            subscription,
            evicted: AtomicBool::new(false),
            unwaited,
        })
    }

    /// Whether a wait for room took the subscription out.
    pub(crate) fn evicted(&self) -> bool {
        self.evicted.load(Ordering::Relaxed)
    }

    /// No longer waited for: what to tell the subscriber.
    fn evict(&self) -> Eviction {
        self.evicted.store(true, Ordering::Relaxed);
        Eviction {
            subscription: self.subscription.clone(),
            id: self.id.load(Ordering::Relaxed),
            uid: self.uid,
            pid: self.pid,
        }
    }

    /// The publisher's number for the subscription.
    #[cfg(feature = "tracing")]
    pub(crate) fn id(&self) -> u64 {
        self.id.load(Ordering::Relaxed)
    }

    /// Why an ended subscription ended, the first of its reasons.
    #[cfg(feature = "tracing")]
    pub(crate) fn end_reason(&self) -> &'static str {
        if self.dead.get() {
            "death"
        } else if self.hung_up.load(Ordering::Relaxed) {
            "hung up"
        } else {
            "closed"
        }
    }

    /// Where the subscriber has read up to, no lower than where it started.
    fn read(&self) -> u64 {
        self.control.read().max(self.start.load(Ordering::Relaxed))
    }

    /// After the commit that made `seq`: wake a wait not woken yet; the caller makes a futex wake.
    fn wake(&self, seq: u32) -> Wanted {
        let state = self.control.state().load();
        if state & WAITING == 0 {
            // Between waits: the next is another, even with a `state` that matches a woken one.
            self.woken.store(0, Ordering::Relaxed);
            return Wanted::No;
        }
        if state == self.woken.load(Ordering::Relaxed) {
            return Wanted::No;
        }
        // A wait on this `seq` saw the commit: a wake may land before it sleeps and end nothing.
        if state & !(WAITING | CLOSED) == seen_field(seq) {
            return Wanted::No;
        }
        let Some(socket) = &self.socket else {
            self.woken.store(state, Ordering::Relaxed);
            return Wanted::Futex;
        };
        match send_wake(socket.as_fd()) {
            Sent::Pending => {}
            Sent::Closed => self.hung_up.store(true, Ordering::Relaxed),
            // Not counted as woken: the next commit sends again.
            Sent::Failed => return Wanted::Sent,
        }
        self.woken.store(state, Ordering::Relaxed);
        Wanted::Sent
    }

    /// The subscriber's process died, or it dropped the subscription or its wake socket.
    pub(crate) fn ended(&self) -> bool {
        self.dead.get()
            || self.hung_up.load(Ordering::Relaxed)
            || self.control.state().load() & CLOSED != 0
    }

    pub(crate) fn dead(&self) -> bool {
        self.dead.get()
    }

    /// The subscription as its control page reports it, against the publisher's `write`.
    fn info(&self, write: u64) -> SubscriberInfo {
        SubscriberInfo {
            id: self.id.load(Ordering::Relaxed),
            uid: self.uid,
            pid: self.pid,
            // The subscriber writes `read`: one ahead of `write` is a wrong report, not a lag.
            lag_bytes: write.saturating_sub(self.control.read()),
            lost: self.control.lost(),
            waiting: self.control.state().load() & WAITING != 0,
            evicted: self.evicted(),
            unwaited: self.unwaited,
            pinned: self.pinned(),
        }
    }

    /// The slot this subscription's pin word names: what [`Pins::load_pins`] counts for it.
    fn pinned(&self) -> Option<u32> {
        let pins = self.control.pins() > 0;
        pins.then(|| self.control.pin(0))
            .and_then(|pin| pin.checked_sub(1))
    }
}

/// A subscription a wait for room took out, to tell its subscriber and log once the topic's lock
/// is let go: a binder call made under it could run a death notice that takes the lock.
pub(crate) struct Eviction {
    subscription: Strong<dyn ISubscription>,
    id: u64,
    uid: u32,
    pid: i32,
}

impl Eviction {
    /// Tell the subscriber, and log it for the topic of `payload` that waited `waited`.
    pub(crate) fn tell(self, payload: &str, waited: Duration) {
        log::warn!(
            "rsbinder-topic {payload}: took out subscription #{} of uid {} pid {}, which kept a \
             publish waiting {waited:?}",
            self.id,
            self.uid,
            self.pid
        );
        event!(
            warn,
            payload,
            id = self.id,
            uid = self.uid,
            pid = self.pid,
            waited = ?waited,
            "subscription taken out"
        );
        // One way: nothing to wait for, and a subscriber gone already needs no telling.
        let _ = self.subscription.r#evicted();
    }
}

/// One topic's subscriptions, under the writer's lock; removals are returned to drop after it.
#[derive(Default)]
pub(crate) struct Links {
    links: Vec<Arc<Link>>,
    /// Bumped by every change of `links`; `changed` is raised with it until the unlock takes it.
    generation: u64,
    changed: bool,
    /// The number the last subscription taken in was given; the first is 1.
    last_id: u64,
    /// Wake bytes sent.
    #[cfg(test)]
    sends: u64,
}

impl Links {
    pub(crate) fn len(&self) -> usize {
        self.links.len()
    }

    pub(crate) fn of_uid(&self, uid: u32) -> usize {
        self.links.iter().filter(|link| link.uid == uid).count()
    }

    /// Each subscription as its control page reports it, against the publisher's `write`.
    pub(crate) fn infos(&self, write: u64) -> Vec<SubscriberInfo> {
        self.links.iter().map(|link| link.info(write)).collect()
    }

    /// Add a subscription that starts at `start`; the number it is given.
    pub(crate) fn push(&mut self, link: Arc<Link>, start: u64) -> u64 {
        self.last_id += 1;
        link.start.store(start, Ordering::Relaxed);
        link.id.store(self.last_id, Ordering::Relaxed);
        self.links.push(link);
        self.bump();
        self.last_id
    }

    /// The list as it is now: its generation and its length.
    pub(crate) fn subscribers(&self) -> Subscribers {
        Subscribers {
            generation: self.generation,
            count: self.links.len(),
        }
    }

    /// Whether the list changed since the last call, which lowers the flag.
    pub(crate) fn take_changed(&mut self) -> bool {
        std::mem::take(&mut self.changed)
    }

    fn bump(&mut self) {
        self.generation += 1;
        self.changed = true;
    }

    /// The lowest read position among the subscriptions waited for, each as its control
    /// page reports it and no lower than where it started; `u64::MAX` with none. A slot whose
    /// record ends at or below it is one no subscriber still has to read (`pool.rs`), and a record
    /// that overwrites nothing above it is one a publish need not wait for (`backpressure.rs`).
    pub(crate) fn lowest_read(&self) -> u64 {
        let reads = self.waited_for().map(|link| link.read());
        reads.min().unwrap_or(u64::MAX)
    }

    /// The subscriptions a publish reads past or waits for: none ended, taken out or unwaited.
    fn waited_for(&self) -> impl Iterator<Item = &Arc<Link>> {
        self.links
            .iter()
            .filter(|link| !link.ended() && !link.evicted() && !link.unwaited)
    }

    /// Take out every subscription waited for that has not read up to `need`: what to tell them.
    pub(crate) fn evict_behind(&self, need: u64) -> Vec<Eviction> {
        let behind = self.waited_for().filter(|link| link.read() < need);
        behind.map(|link| link.evict()).collect()
    }

    /// Take out the subscription waited for that has read the least, the first of a tie; `None`
    /// with none left.
    pub(crate) fn evict_lowest(&self) -> Option<Eviction> {
        let lowest = self.waited_for().min_by_key(|link| link.read())?;
        Some(lowest.evict())
    }

    /// After the commit that made `seq`: a byte to each socket waiter, once per wait; whether one
    /// waits on the futex (§5.5, §5.5a).
    pub(crate) fn wake(&mut self, seq: u32) -> bool {
        let mut futex = false;
        // Every link, not up to the first futex one: each remembers the wait it is woken for.
        for link in self.links.iter().filter(|link| !link.ended()) {
            match link.wake(seq) {
                Wanted::No => {}
                Wanted::Futex => futex = true,
                Wanted::Sent => {
                    #[cfg(test)]
                    {
                        self.sends += 1;
                    }
                }
            }
        }
        futex
    }

    /// The wake bytes sent so far.
    #[cfg(all(
        test,
        not(loom),
        any(target_os = "linux", target_os = "android", target_os = "freebsd")
    ))]
    pub(crate) fn sends(&self) -> u64 {
        self.sends
    }

    /// Take a wait in `state` as woken already in every link, as one `2^30` commits back is.
    #[cfg(all(
        test,
        not(loom),
        any(target_os = "linux", target_os = "android", target_os = "freebsd")
    ))]
    pub(crate) fn take_as_woken(&self, state: u32) {
        for link in &self.links {
            link.woken.store(state, Ordering::Relaxed);
        }
    }

    /// Take out the subscriptions that ended.
    pub(crate) fn prune(&mut self) -> Vec<Arc<Link>> {
        let gone = pool::take_ended(&mut self.links, |link| link.ended());
        if !gone.is_empty() {
            self.bump();
        }
        gone
    }

    /// Take out the subscription flagged by `dead`.
    ///
    /// Its pin word goes with it: a slot it pinned is lent again.
    pub(crate) fn remove(&mut self, dead: &Arc<Dead>) -> Option<Arc<Link>> {
        let at = self
            .links
            .iter()
            .position(|link| Arc::ptr_eq(&link.dead, dead))?;
        self.bump();
        Some(self.links.swap_remove(at))
    }
}

impl Readers for Links {
    fn lowest_read(&self) -> u64 {
        Links::lowest_read(self)
    }
}

impl Pins for Links {
    fn load_pins(&self, pinned: &mut Vec<u32>) {
        pinned.clear();
        pinned.extend(self.links.iter().filter_map(|link| link.pinned()));
    }
}
