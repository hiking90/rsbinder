// Copyright 2026 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The receiving end of a topic (plan 15 §5.1a, §5.4a, §5.5, §5.8).
//!
//! [`Subscriber::request_starting`] takes the steps SUB1–SUB8 of the plan: it checks the binder,
//! makes the control page and the token, links to the publisher's death, makes the call, checks
//! the reply, maps the topic memory and sets the read position. From the control page on, every
//! way out that is not a subscriber drops the page with `CLOSED` set in it and calls
//! `ITopic.unsubscribed`, so a publisher that added the subscription before its reply was lost
//! takes it out then, or, if it predates the call, at its next publish.
//!
//! A receive that waits looks at the ring, spins a little (`rsbinder::fmq::shm::spin`), and
//! sleeps on the topic's `seq` by the protocol in `wait.rs`.

use std::any::Any;
use std::fmt;
use std::marker::PhantomData;
#[cfg(feature = "tokio")]
use std::os::fd::OwnedFd;
use std::os::fd::{AsFd, BorrowedFd};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};
#[cfg(feature = "tokio")]
use std::task::Poll;
use std::time::{Duration, Instant};

use rsbinder::fmq::shm::spin::SpinGauge;
use rsbinder::fmq::Descriptor;
use rsbinder::{
    BinderResult, Interface, ParcelFileDescriptor, SIBinder, Status, StatusCode, Strong,
};
#[cfg(feature = "tokio")]
use tokio::io::{unix::AsyncFd, Interest};

use crate::aidl::ISubscription::BnSubscription;
use crate::aidl::ITopic::{ITopic, ERROR_VERSION, FLAG_UNWAITED, WAKE_FD, WAKE_FUTEX};
use crate::aidl::Pool::Pool;
use crate::aidl::SubscribeRequest::SubscribeRequest;
use crate::aidl::TopicEndpoint::TopicEndpoint;
use crate::connect::{refuse, status_of, Asking, Token};
use crate::layout::{self, ControlPage, Loaded, LoadedPool, CLOSED, HEADER_OFFSET, VERSION};
use crate::link::{link_death, Dead};
use crate::pool::{PoolReader, MAX_PINS};
use crate::receive::{Held, TypedReader};
use crate::ring::{self, Loads, Reader};
use crate::trace::event;
use crate::wait::{
    decide, Died, Local, Looked, Next, Parts, Slept, Until, Words, ABANDON, ALL, INTERRUPTED,
    NOTICE,
};
#[cfg(feature = "tokio")]
use crate::wait::{on_pool, Armed, Leftover, REACTOR_ENDS};
use crate::wake::{self, FdWake};
use crate::{
    poll, Bytes, Closed, Payload, RecvError, Sample, SubscriberStats, TopicKind, Trust, Trusted,
    Untrusted,
};

/// Where a subscription starts reading:
/// [`SubscriberBuilder::start_at`](crate::SubscriberBuilder::start_at).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Start {
    /// As the topic's kind says, for each connection: [`Newest`](Self::Newest) on a
    /// [`TopicKind::State`] topic, whose newest record is its current value, and
    /// [`Next`](Self::Next) on a [`TopicKind::Event`] topic.
    #[default]
    Auto,
    /// At the next record: the first one published after the publisher took the subscription.
    /// The records already in the ring are not returned. A
    /// [`NamedSubscriber`](crate::NamedSubscriber)'s later connection to a publisher it does not
    /// remember starts at that ring's oldest record, or on a [`TopicKind::State`] topic at its
    /// newest; one to a publisher it remembers starts here.
    Next,
    /// At the newest record, so that the first receive returns the current value, then on from
    /// there. On a topic with no record yet, as `Next`. A
    /// [`NamedSubscriber`](crate::NamedSubscriber) connected again to a publisher it read before
    /// starts at that publisher's newest record as well, unless that is the record the earlier
    /// connection returned last: then at the record after it.
    Newest,
    /// At the oldest record still in the ring: as much history as the ring holds. On a
    /// [`TopicKind::State`] topic, whose receives return the newest value, as `Newest`. A
    /// [`NamedSubscriber`](crate::NamedSubscriber) connected again to an event topic's publisher
    /// it remembers starts at [`Next`](Self::Next).
    Oldest,
}

impl Start {
    /// This start on a topic of `kind`: never [`Auto`](Self::Auto).
    pub(crate) fn on(self, kind: TopicKind) -> Self {
        match (self, kind) {
            (Self::Auto | Self::Oldest, TopicKind::State) => Self::Newest,
            (Self::Auto, _) => Self::Next,
            (start, _) => start,
        }
    }
}

/// How the publisher wakes a subscriber that waits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Wake {
    /// A futex on a word of the topic's memory: one wake system call per commit serves every
    /// subscriber of this kind that sleeps, however many. A wait holds a thread: `recv` the
    /// calling one, `recv_async` a wait thread of rsbinder's own, which is never queued.
    ///
    /// Linux and Android. FreeBSD has no futex wait on a word of a read-only mapping, which is
    /// how a subscriber maps the topic's memory (`rsbinder::fmq::shm::RO_WAIT`): there a
    /// subscriber that asks for this one, or takes the default, is woken as with
    /// [`Fd`](Self::Fd), its file descriptors and its publish cost included.
    #[default]
    Futex,
    /// A byte on a socket of this subscription alone, which the publisher sends without waiting
    /// when a commit finds the subscriber waiting: one system call per such subscriber. The
    /// subscription has file descriptors to poll ([`Wait`](crate::Wait)), so one thread can wait
    /// for several with [`wait_any`](crate::wait_any) or an event loop of its own, and
    /// `recv_async` waits on the runtime's reactor without holding a thread. One file descriptor
    /// to poll; the subscription holds two in this process (both ends of a socket pair it makes,
    /// one to poll and one to wake its own waits with) and the publisher one. From its first
    /// `recv_async` on it holds a third: a duplicate of the one to poll, which the runtime's
    /// reactor watches, so that an event loop of the caller's may register the one to poll with
    /// that same runtime.
    Fd,
}

impl Wake {
    /// The wake a subscription asking for this one gets here: [`Fd`](Self::Fd) where a subscriber
    /// cannot sleep on the topic's read-only memory (`shm::RO_WAIT`), else this one.
    pub(crate) const fn on_this_system(self) -> Self {
        if rsbinder::fmq::shm::RO_WAIT {
            self
        } else {
            Wake::Fd
        }
    }
}

/// The largest ring a subscriber maps unless its builder says otherwise (plan 15 field D12).
#[cfg(target_pointer_width = "64")]
pub(crate) const DEFAULT_MAX_RING: usize = 256 << 20;
/// The largest ring a subscriber maps unless its builder says otherwise (plan 15 field D12).
#[cfg(not(target_pointer_width = "64"))]
pub(crate) const DEFAULT_MAX_RING: usize = 16 << 20;
/// The largest pool a subscriber maps unless its builder says otherwise (plan 15 field D12).
#[cfg(target_pointer_width = "64")]
pub(crate) const DEFAULT_MAX_POOL: usize = 1 << 30;
/// The largest pool a subscriber maps unless its builder says otherwise (plan 15 field D12).
#[cfg(not(target_pointer_width = "64"))]
pub(crate) const DEFAULT_MAX_POOL: usize = 256 << 20;

/// How a subscriber subscribes: the settings of a [`SubscriberBuilder`](crate::SubscriberBuilder).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Settings {
    pub(crate) start: Start,
    pub(crate) max_ring_bytes: usize,
    pub(crate) max_pool_bytes: usize,
    pub(crate) wake: Wake,
    pub(crate) unwaited: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            start: Start::Auto,
            max_ring_bytes: DEFAULT_MAX_RING,
            max_pool_bytes: DEFAULT_MAX_POOL,
            wake: Wake::Futex.on_this_system(),
            unwaited: false,
        }
    }
}

impl Settings {
    /// The `SubscribeRequest.flags` these ask for.
    fn flags(&self) -> i32 {
        if self.unwaited {
            FLAG_UNWAITED
        } else {
            0
        }
    }
}

/// The receiving end of a topic of `T`, made by a [`builder`](Self::builder):
/// [`subscribe`](crate::SubscriberBuilder::subscribe) for a topic's binder.
///
/// It maps the topic's memory read-only and reads records at its own pace; nothing it does
/// reaches the publisher or another subscriber. Dropping it ends the subscription and tells the
/// publisher with a one-way call, which takes it out then. The drop does not wait for the
/// publisher's lock: a publisher of this process that holds it, as a lossless publish waiting for
/// room does, takes the subscription out as it lets go. A publisher of `rsbinder-topic` 0.1 does
/// not know the call and takes it out at its next publish or subscription.
///
/// # Receiving
///
/// | Call | No record unread |
/// |---|---|
/// | [`try_recv`](Self::try_recv), [`try_latest`](Self::try_latest) | [`RecvError::Empty`] at once |
/// | [`recv`](Self::recv), [`recv_latest`](Self::recv_latest) | waits for one |
/// | [`recv_timeout`](Self::recv_timeout) | waits, then [`RecvError::Timeout`] |
/// | `recv_async` (`tokio` feature) | on a wait thread; with [`Wake::Fd`], the reactor |
/// | [`Wait`](crate::Wait), [`wait_any`](crate::wait_any) ([`Wake::Fd`]) | the caller polls |
///
/// A wait first looks at the ring for up to 20 µs, the policy of
/// `rsbinder::fmq::shm::spin`, then sleeps until the publisher commits, as
/// [`wake`](crate::SubscriberBuilder::wake) says: on a word of the topic's memory, for which the
/// publisher makes one wake system call per commit when some subscriber sleeps, whatever their
/// number, and none when none does; or on file descriptors of the subscription. An
/// [`Interrupter`] ends a wait from another thread.
///
/// # Vouching for the publisher
///
/// `M` says whether this subscriber vouches for its publisher, which decides how a value the
/// publisher lent is read ([`Sample`]). A builder makes an [`Untrusted`] subscriber; on a topic of
/// [`Bytes`], `unsafe` [`trust_publisher`](Subscriber::trust_publisher) makes it
/// [`Trusted`](crate::Trusted).
#[must_use = "dropping the subscriber at once ends the subscription at once"]
pub struct Subscriber<T: Payload, M: Trust = Untrusted> {
    /// Raises `ABANDON` on drop, first of the fields: a pool wait lets go of the memory now.
    _abandon: Abandon,
    reader: TypedReader<T, Loaded>,
    control: Closing,
    /// [`Wake::Fd`]'s fd on the reactor, which holds `local` until it drops.
    #[cfg(feature = "tokio")]
    reactor: Option<Reactor>,
    local: Arc<Local<Parts>>,
    spin: SpinGauge,
    /// What the latest look found, which every look sets; a wait decides on it.
    looked: Looked,
    /// Values returned and records that failed to decode, for [`SubscriberStats`].
    received: u64,
    decode_errors: u64,
    /// The wait a `recv_async` handed to a wait thread, which the next wait joins.
    #[cfg(feature = "tokio")]
    leftover: Arc<Leftover>,
    /// The token the publisher links to; alive as long as the subscription.
    _token: SIBinder,
    /// On the publisher's binder; `None` when the publisher is in this process.
    _death: Option<rsbinder::DeathLink>,
    /// Set by the death notice of the publisher's binder, which `DIED` alone does not tell.
    dead: Arc<Dead>,
    /// A look read the topic's end record: the publisher refuses every later subscription.
    read_end: bool,
    /// The death notice of the publisher's binder tells of its process: on kernel binder alone.
    death_ends_ring: bool,
    /// What keeps the session of an RPC binder open; dropped after the death link it serves.
    session: Option<Arc<dyn Any + Send + Sync>>,
    ring: RingId,
    kind: TopicKind,
    /// The publisher's number for the subscription; `None` from a publisher that sends none.
    id: Option<u64>,
    /// The name of the topic's payload type, as the publisher compares it.
    type_name: String,
    /// A receive has returned a [`RecvError::Closed`], whose event is then emitted.
    #[cfg(feature = "tracing")]
    told_closed: bool,
    /// A test's pause before a wait loads the `seq` it decides on.
    #[cfg(test)]
    pub(crate) before_seen: Option<Box<dyn FnMut() + Send + Sync>>,
    /// A test's pause before a wait sleeps.
    #[cfg(test)]
    pub(crate) about_to_park: Option<Box<dyn FnMut() + Send + Sync>>,
    /// What the last sync wait did, for a test that reports a slow one.
    #[cfg(all(test, feature = "tokio"))]
    pub(crate) trace: Trace,
    _trust: PhantomData<fn() -> M>,
}

/// The steps of one sync wait: how long it took to join the pool's, and each sleep.
#[cfg(all(test, feature = "tokio"))]
#[derive(Default)]
#[allow(
    dead_code,
    reason = "read by `wait_tests`, which runs on Linux and Android only"
)]
pub(crate) struct Trace {
    pub(crate) join: Duration,
    /// How each sleep ended, how long it lasted, and the `seq` it slept on.
    pub(crate) parks: Vec<(Slept, Duration, u32)>,
}

/// Which memory a topic's ring is: its memfd's device and inode, the same however the publisher
/// was reached, through whichever binder or socket.
pub(crate) type RingId = (u64, u64);

/// Marks the page `CLOSED` and tells `topic` on drop, while the later death link and session live.
struct Closing {
    page: Arc<ControlPage>,
    /// `None` once told.
    topic: Option<Strong<dyn ITopic>>,
}

impl Drop for Closing {
    fn drop(&mut self) {
        self.page.state().fetch_or(CLOSED, Ordering::Release);
        if let Some(topic) = self.topic.take() {
            // A call panics on a thread whose locals are gone (`DeathLink`); a failed one is left.
            let _ = catch_unwind(AssertUnwindSafe(move || {
                let _ = topic.r#unsubscribed();
                drop(topic);
            }));
        }
    }
}

impl<T: Payload> Subscriber<T> {
    /// A builder of a subscriber of `T`, which subscribes in its last call: one topic's binder
    /// ([`subscribe`](crate::SubscriberBuilder::subscribe)) or a name
    /// ([`subscribe_named`](crate::SubscriberBuilder::subscribe_named)).
    pub fn builder() -> crate::SubscriberBuilder<T> {
        crate::SubscriberBuilder::new()
    }

    /// [`SubscriberBuilder::subscribe`](crate::SubscriberBuilder::subscribe), with where it
    /// starts chosen once the reply says which topic it is and of what kind. Nothing of the
    /// subscription call depends on it: the start is this side's to apply. With
    /// [`Start::Newest`], the index beside it is that of a record an earlier connection to the
    /// same ring returned last, which the subscriber steps over unread when it is still the
    /// newest. [`Start::Auto`] is taken as the kind says.
    pub(crate) fn request_starting(
        topic: &SIBinder,
        policy: &Settings,
        start: impl FnOnce(RingId, TopicKind) -> (Start, Option<u32>),
    ) -> BinderResult<Self> {
        layout::check_target().map_err(status_of)?;
        // The publisher's call on the token tells of an eviction, and needs a connection to go on.
        use rsbinder::TransportCaps as Caps;
        Caps::__require_of_binder(topic, Caps::CALLBACKS, "a topic subscription")?;
        let death_ends_ring = Caps::__on_driver(topic);
        let service: Strong<dyn ITopic> = topic.clone().into_interface()?;
        let (fd, page) = ControlPage::create(MAX_PINS).map_err(status_of)?;
        // From here on every way out tells the publisher, which may have taken the subscription.
        let control = Closing {
            page: Arc::new(page),
            topic: Some(service.clone()),
        };
        let local = Arc::new(Local::new());
        let token = Token {
            local: Arc::downgrade(&local),
        };
        let token = BnSubscription::new_binder(token).as_binder();
        let dead = Arc::new(Dead::default());
        let died = Died {
            local: local.clone(),
            dead: dead.clone(),
        };
        let death = link_death(topic, died)?;
        // `Wake::Fd`: a pair of this side's own; the publisher and this process send, it polls.
        let (fd_wake, sent) = match policy.wake {
            Wake::Futex => (None, None),
            Wake::Fd => {
                let (theirs, polled) = wake::pair().map_err(StatusCode::from)?;
                let local = theirs.try_clone().map_err(StatusCode::from)?;
                let sent = ParcelFileDescriptor::new(theirs);
                let fd_wake = FdWake::new(polled, local).map_err(StatusCode::from)?;
                (Some(fd_wake), Some(sent))
            }
        };
        let request = SubscribeRequest {
            version: VERSION as i32,
            r#type: T::type_name().to_owned(),
            token: Some(token.clone()),
            control: Some(ParcelFileDescriptor::from(fd)),
            pins: MAX_PINS as i32,
            wake: match policy.wake {
                Wake::Futex => WAKE_FUTEX,
                Wake::Fd => WAKE_FD,
            },
            wakeFd: sent,
            flags: policy.flags(),
        };
        let endpoint = {
            let _asking = Asking::new(&request);
            service.r#subscribe(&request)?
        };
        // The publisher holds its own fds now; this side keeps the mapping and a duplicate.
        drop(request);
        // A bit asked for and left out is one the publisher did not take; `control` tells it.
        if endpoint.flags != policy.flags() {
            log::error!(
                "topic: cannot subscribe, the publisher took flags {:#x} of {:#x}",
                endpoint.flags,
                policy.flags()
            );
            return Err(StatusCode::InvalidOperation.into());
        }
        let kind = TopicKind::from_wire(endpoint.topicKind).ok_or_else(|| {
            log::error!(
                "topic: cannot subscribe, a topic of kind {}",
                endpoint.topicKind
            );
            StatusCode::BadValue
        })?;
        let (memory, ring) = map_endpoint(&endpoint, policy.max_ring_bytes)?;
        let pool = match &endpoint.pool {
            Some(pool) => {
                let pool = map_pool(pool, policy.max_pool_bytes)?;
                Some(PoolReader::new(pool, control.page.clone()))
            }
            None => None,
        };
        local.set_words(Parts {
            seq: memory.seq(),
            control: control.page.clone(),
            fd: fd_wake,
        });
        let (chosen, skip) = start(ring, kind);
        let start = match chosen.on(kind) {
            // The bits of the position and the index, as the publisher wrote them.
            Start::Next | Start::Auto => ring::Start::Latest {
                at: endpoint.start as u64,
                index: endpoint.startIndex as u32,
            },
            Start::Newest => ring::Start::Last { skip },
            Start::Oldest => ring::Start::Oldest,
        };
        let reader = Reader::attach(memory, start).map_err(|ring::Corrupted(what)| {
            log::error!("topic: cannot subscribe, the topic's memory is corrupted: {what}");
            StatusCode::BadValue
        })?;
        // A publisher that names none took only this side's own name.
        let type_name = match endpoint.typeName.as_str() {
            "" => T::type_name().to_owned(),
            named => named.to_owned(),
        };
        event!(
            debug,
            payload = type_name.as_str(),
            id = endpoint.id as u64,
            kind = ?kind,
            "subscribed"
        );
        Ok(Self {
            _abandon: Abandon {
                local: local.clone(),
            },
            reader: match kind {
                TopicKind::State => TypedReader::new(reader, pool).skipping_lost(),
                _ => TypedReader::new(reader, pool),
            },
            control,
            #[cfg(feature = "tokio")]
            reactor: None,
            local,
            spin: SpinGauge::default(),
            looked: Looked::Exact,
            received: 0,
            decode_errors: 0,
            #[cfg(feature = "tokio")]
            leftover: Arc::default(),
            _token: token,
            _death: death,
            dead,
            read_end: false,
            death_ends_ring,
            session: None,
            ring,
            kind,
            // The bits of a `u64`, as the publisher wrote them.
            id: Some(endpoint.id as u64).filter(|&id| id != 0),
            type_name,
            #[cfg(feature = "tracing")]
            told_closed: false,
            #[cfg(test)]
            before_seen: None,
            #[cfg(test)]
            about_to_park: None,
            #[cfg(all(test, feature = "tokio"))]
            trace: Trace::default(),
            _trust: PhantomData,
        })
    }

    /// This subscriber, keeping `session` until it drops.
    pub(crate) fn with_session(mut self, session: Arc<dyn Any + Send + Sync>) -> Self {
        self.session = Some(session);
        self
    }
}

impl<T: Payload, M: Trust> Subscriber<T, M> {
    /// Which memory this subscription reads.
    pub(crate) fn ring(&self) -> RingId {
        self.ring
    }

    /// The index of the record this subscription returned last, of a value or of one that failed
    /// to decode; before one, the index it was started to skip
    /// ([`request_starting`](Subscriber::request_starting)).
    pub(crate) fn last_index(&self) -> Option<u32> {
        self.reader.last_index()
    }

    /// The kind of the topic, as its publisher declared it.
    pub fn topic_kind(&self) -> TopicKind {
        self.kind
    }

    /// The publisher's number for this subscription, as its
    /// [`SubscriberInfo::id`](crate::SubscriberInfo::id) names it. `None` from a publisher of
    /// `rsbinder-topic` 0.1, which gives none.
    pub fn id(&self) -> Option<u64> {
        self.id
    }

    /// The name of the topic's payload type, as its publisher compares it: for a subscriber of
    /// [`AnyType`](crate::AnyType), what its records are. A publisher of `rsbinder-topic` 0.1
    /// names none and took only this subscriber's own name, which this is then.
    pub fn topic_type(&self) -> &str {
        &self.type_name
    }

    /// Whether a receive that asked for the newest value with `latest` returns the newest:
    /// always on a state topic (plan 15 field §3.7).
    pub(crate) fn reads_latest(&self, latest: bool) -> bool {
        latest || self.kind == TopicKind::State
    }

    /// The next value, without waiting.
    ///
    /// [`RecvError::Empty`] when no record is unread. After the publisher's process died, every
    /// record it committed is still returned, and then
    /// [`Closed::PublisherDied`](crate::Closed::PublisherDied).
    ///
    /// On a [`TopicKind::State`] topic every receive returns the newest value, as
    /// [`try_latest`](Self::try_latest) does: the values before it are past values, skipped and
    /// not counted as lost, and no receive returns [`RecvError::Lagged`].
    pub fn try_recv(&mut self) -> Result<T, RecvError> {
        self.look(false)
    }

    /// The newest value, without waiting; the records before it are skipped and not reported as
    /// lost. [`RecvError::Empty`] when no record is unread.
    ///
    /// A lent value ([`Publisher::loan_slice`](crate::Publisher::loan_slice)) that the publisher
    /// took back before this call pinned its slot was replaced by a newer value, which the call
    /// goes on to, as to any newer record. One call goes past at most four such values and
    /// reports a fifth as lost, [`RecvError::Lagged`]`(1)`, so a publisher that keeps publishing
    /// holds no call. A call that finds no newer record after such a value reports it lost as well.
    /// On a [`TopicKind::State`] topic the call gives up with [`RecvError::Empty`] instead; the
    /// next receive reads the newer value.
    ///
    /// On a topic that has ended, the newest value this subscriber has not returned comes first,
    /// and the next call reports the end.
    pub fn try_latest(&mut self) -> Result<T, RecvError> {
        self.look(true)
    }

    /// The next value, waiting for one.
    ///
    /// Returns what [`try_recv`](Self::try_recv) does once a record is unread, or
    /// [`RecvError::Cancelled`] when an [`Interrupter`] ends the wait. After the publisher's
    /// process died, it returns the records committed before the death and then
    /// [`Closed::PublisherDied`](crate::Closed::PublisherDied) without waiting.
    ///
    /// Before it sleeps the wait looks at the ring, and for a while watches the publisher's
    /// committed position, so a record committed meanwhile is returned without a sleep. A sleep
    /// ends at the wake the publisher sends after a commit and the bump of the topic's `seq` that
    /// announces it (a bump before the sleep keeps it from sleeping, a bump alone ends none), at
    /// an event of this process (an interrupt, the publisher's death notice, an eviction), or
    /// when the futex wait returns early, as at a signal (`EINTR`); the wait then looks again. A
    /// publisher that breaks the protocol and commits a record with no wake after it may leave a
    /// wait without a bound asleep: the next receive returns that record, as each looks before it
    /// waits, and [`recv_timeout`](Self::recv_timeout) returns [`RecvError::Timeout`] at its bound.
    pub fn recv(&mut self) -> Result<T, RecvError> {
        self.wait(None, false)
    }

    /// [`recv`](Self::recv) with a bound: [`RecvError::Timeout`] once `timeout` passes with no
    /// record unread. A `timeout` too long for an `Instant` waits without one.
    pub fn recv_timeout(&mut self, timeout: Duration) -> Result<T, RecvError> {
        let deadline = Instant::now().checked_add(timeout);
        match deadline {
            Some(deadline) => self.wait(Some(deadline), false),
            None => self.wait(None, false),
        }
    }

    /// The newest value, waiting until some record is unread: [`try_latest`](Self::try_latest)
    /// after the wait [`recv`](Self::recv) makes.
    pub fn recv_latest(&mut self) -> Result<T, RecvError> {
        self.wait(None, true)
    }

    /// [`recv_latest`](Self::recv_latest) with a bound: [`RecvError::Timeout`] once `timeout`
    /// passes with no record unread. A `timeout` too long for an `Instant` waits without one.
    pub fn recv_latest_timeout(&mut self, timeout: Duration) -> Result<T, RecvError> {
        self.wait(Instant::now().checked_add(timeout), true)
    }

    /// [`recv`](Self::recv) for an async caller.
    ///
    /// With [`Wake::Futex`] the wait sleeps on a wait thread of rsbinder's own (or the calling
    /// thread inside a binder transaction), so it holds that thread, not an executor thread, for
    /// as long as it lasts. Those threads are not capped and an idle one is reused, so a wait is
    /// never queued behind other waits, and none takes a thread of the runtime's blocking pool;
    /// no runtime is needed for it. With [`Wake::Fd`]
    /// it waits on the runtime's reactor (`tokio::io::unix::AsyncFd`) and holds no thread. That
    /// reactor is the one of the runtime the first such call ran on, and later calls wait on it
    /// from any runtime: a `current_thread` runtime that no longer runs `block_on` wakes none of
    /// them until it is dropped; a wait whose reactor's runtime is dropped registers again with
    /// the runtime it runs on.
    ///
    /// Cancel-safe: dropping the future loses no record. A wait no thread has started is taken
    /// back at the drop, and one that has started is woken, so the next receive waits only for
    /// that thread to leave it. That drop blocks, as [`Interrupter::interrupt`] does, until the
    /// wait thread is out of its sleep: dropped on an executor thread, as by an expired
    /// `tokio::time::timeout`, it holds that thread until the wait thread is scheduled. A future
    /// leaked rather than dropped leaves its wait running: the
    /// next receive that may wait returns a record already unread, and else joins that wait
    /// before it waits itself. The join lasts until that wait ends, as any wait does, at a
    /// commit, an interrupt or a death. A [`recv_timeout`](Self::recv_timeout) whose
    /// `timeout` passes first looks at the ring once more and does not wait. Besides `recv`'s
    /// results, [`RecvError::Runtime`] when no thread can be started for the wait, or the
    /// subscription's file descriptor cannot be duplicated for the reactor (`EMFILE`) or the
    /// reactor cannot take it.
    ///
    /// # Panics
    ///
    /// With [`Wake::Fd`], outside a Tokio runtime or in one whose IO driver is off, as
    /// `AsyncFd::register` does. On FreeBSD that is every subscriber, whatever wake it asked
    /// for (see [`Wake::Futex`]).
    #[cfg(feature = "tokio")]
    pub async fn recv_async(&mut self) -> Result<T, RecvError> {
        self.wait_async_with(|subscriber| subscriber.look(false))
            .await
    }

    /// An async wait until `look` finds other than `Empty`; `look` holds no borrow.
    #[cfg(feature = "tokio")]
    pub(crate) async fn wait_async_with<V>(
        &mut self,
        mut look: impl FnMut(&mut Self) -> Result<V, RecvError>,
    ) -> Result<V, RecvError> {
        if self.local.words().fd.is_some() {
            return self.recv_on_reactor(look).await;
        }
        loop {
            if self.leftover.busy() {
                // Before the join, as `wait_with` looks; it leaves `ABANDON` to the wait still out.
                match look(self) {
                    Err(RecvError::Empty) => {}
                    other => return other,
                }
                self.leftover.join_async().await;
            }
            self.local.take(ABANDON);
            match look(self) {
                Err(RecvError::Empty) => {}
                other => return other,
            }
            if self.cancelled() {
                return Err(RecvError::Cancelled);
            }
            let seen = self.seen();
            if self.next(seen, ALL) == Next::Look {
                yield_once().await;
                continue;
            }
            #[cfg(test)]
            if let Some(hook) = self.about_to_park.as_mut() {
                hook();
            }
            let ran = on_pool(&self.local, &self.leftover, seen).await;
            if ran.is_err() {
                return Err(RecvError::Runtime(std::io::ErrorKind::Other));
            }
        }
    }

    /// [`wait_async_with`](Self::wait_async_with) of a [`Wake::Fd`] subscription: on the reactor.
    #[cfg(feature = "tokio")]
    async fn recv_on_reactor<V>(
        &mut self,
        mut look: impl FnMut(&mut Self) -> Result<V, RecvError>,
    ) -> Result<V, RecvError> {
        loop {
            match look(self) {
                Err(RecvError::Empty) => {}
                other => return other,
            }
            if self.cancelled() {
                return Err(RecvError::Cancelled);
            }
            let seen = self.seen();
            if self.next(seen, REACTOR_ENDS) == Next::Look {
                yield_once().await;
                continue;
            }
            let reactor = match &mut self.reactor {
                Some(reactor) => reactor,
                none => {
                    let made = Reactor::new(&self.local);
                    none.insert(made.map_err(|error| RecvError::Runtime(error.kind()))?)
                }
            };
            #[cfg(test)]
            if let Some(hook) = self.about_to_park.as_mut() {
                hook();
            }
            // Bytes a drain left make no new edge, so the reactor would not report them.
            let unread = self.local.words().fd.as_ref().is_some_and(FdWake::unread);
            let armed = Armed(&self.local);
            if !self.local.arm_reactor(seen, unread) {
                drop(armed);
                yield_once().await;
                continue;
            }
            let woke = reactor.readable().await;
            drop(armed);
            if woke.is_err() {
                // A reactor that went away with its runtime: the wait goes on with the current one.
                self.reactor = None;
                continue;
            }
        }
    }

    /// A handle that ends this subscriber's wait from another thread.
    pub fn interrupter(&self) -> Interrupter {
        Interrupter {
            target: Target::Subscriber(Arc::downgrade(&self.local)),
        }
    }

    /// What this subscription has received since it was made (plan 15 §5.9a); see
    /// [`SubscriberStats`] for what that counts and what it does not.
    pub fn stats(&self) -> SubscriberStats {
        SubscriberStats {
            received: self.received,
            lost: self.reader.lost(),
            decode_errors: self.decode_errors,
            connections: 1,
        }
    }

    /// Where the next record to return starts.
    pub(crate) fn position(&self) -> u64 {
        self.reader.position()
    }

    /// Where the publisher's committed records end now.
    pub(crate) fn committed(&self) -> u64 {
        self.reader.committed()
    }

    /// Whether the latest look gave up short of the publisher's `write` ([`Looked::GaveUp`]).
    pub(crate) fn gave_up(&self) -> bool {
        matches!(self.looked, Looked::GaveUp(_))
    }

    /// [`Reader::count_lost_before`](crate::ring::Reader::count_lost_before), for a drain that
    /// ends at the end it was [stopped at](Self::stop_at) after a look that gave up, or after
    /// receives that did not move it: the records it counted lost.
    pub(crate) fn count_lost_before(&mut self) -> u64 {
        // The reader may have moved: a wait looks again before it decides to sleep.
        self.looked = Looked::Exact;
        self.reader.count_lost_before()
    }

    /// [`Reader::stop_at`](crate::ring::Reader::stop_at), for a drain that ends at `end`.
    pub(crate) fn stop_at(&mut self, end: Option<u64>) {
        self.reader.stop_at(end);
    }

    /// Whether this subscription saw its publisher end for good: a look read the topic's end
    /// record, or the death notice of the publisher's binder ran. A `DIED` raised for a wake
    /// socket that hung up is neither, nor is a result that failed a check.
    pub(crate) fn saw_publisher_end(&self) -> bool {
        self.read_end || self.dead.get()
    }

    /// Whether no later subscription reaches this ring: its end was read, or its process died.
    pub(crate) fn ring_is_final(&self) -> bool {
        self.read_end || (self.death_ends_ring && self.dead.get())
    }

    /// Clear [`NOTICE`], which a wait ends at and leaves up; whether it was up.
    pub(crate) fn take_notice(&self) -> bool {
        self.local.take(NOTICE)
    }

    /// The next record, or the newest with `latest`, without waiting.
    pub(crate) fn look(&mut self, latest: bool) -> Result<T, RecvError> {
        if self.local.evicted() {
            self.looked = Looked::Exact;
            return self.closing(Err(RecvError::Closed(Closed::Evicted)));
        }
        let before = self.before_look();
        let died = self.local.died();
        let received = match (M::TRUSTED, self.reads_latest(latest)) {
            // SAFETY: `Trusted`, which only `trust_publisher` makes, on its caller's word.
            (true, latest) => unsafe { self.reader.recv_vouched(latest) },
            (false, true) => self.reader.try_latest(),
            (false, false) => self.reader.try_recv(),
        };
        let read = self.reader.position();
        self.settle(received, died, read, before)
    }

    /// `seq` before a look, loaded only after one that gave up: [`decide`] needs it then alone.
    fn before_look(&self) -> Option<u32> {
        match self.looked {
            Looked::GaveUp(_) => Some(self.local.words().seq()),
            Looked::Exact => None,
        }
    }

    /// A receive that waits until `deadline`, or without a bound.
    pub(crate) fn wait(&mut self, deadline: Option<Instant>, latest: bool) -> Result<T, RecvError> {
        self.wait_with(deadline, |subscriber| subscriber.look(latest))
    }

    /// Wait until `look` finds other than `Empty`, or `deadline` passes; `look` holds no borrow.
    pub(crate) fn wait_with<V>(
        &mut self,
        deadline: Option<Instant>,
        mut look: impl FnMut(&mut Self) -> Result<V, RecvError>,
    ) -> Result<V, RecvError> {
        #[cfg(feature = "tokio")]
        {
            #[cfg(test)]
            let joining = Instant::now();
            // Before this wait arms: a wait left on the pool would take the next wake.
            let joined = !self.leftover.busy()
                || match look(self) {
                    // A look arms nothing: a record already unread waits for no turn of the pool.
                    Err(RecvError::Empty) => self.leftover.join(deadline),
                    other => return other,
                };
            #[cfg(test)]
            {
                self.trace = Trace {
                    join: joining.elapsed(),
                    parks: Vec::new(),
                };
            }
            if !joined {
                // One look, which arms nothing: the wait still out keeps `WAITING` and `ABANDON`.
                return match look(self) {
                    Err(RecvError::Empty) => Err(RecvError::Timeout),
                    other => other,
                };
            }
            self.local.take(ABANDON);
        }
        let until = deadline.map(Until::new);
        // After a wake, look without spinning: the publisher has just committed or a bit is up.
        let mut woke = false;
        loop {
            match look(self) {
                Err(RecvError::Empty) => {}
                other => return other,
            }
            if self.cancelled() {
                return Err(RecvError::Cancelled);
            }
            // Stale: past the join no wait of this subscriber is out. Left up, it ends every park.
            self.local.take(ABANDON);
            // At every turn: a look lapped each time finds nothing while `pending` holds.
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Err(RecvError::Timeout);
            }
            if !woke && self.spun(until.as_ref()) {
                // Once: on a ring lapped at every look `pending` holds, so every spin ends at once.
                woke = true;
                continue;
            }
            let seen = self.seen();
            if self.next(seen, ALL) == Next::Look {
                woke = true;
                continue;
            }
            #[cfg(test)]
            if let Some(hook) = self.about_to_park.as_mut() {
                hook();
            }
            let parked_at = Instant::now();
            let slept = self.local.park(seen, until.as_ref());
            #[cfg(all(test, feature = "tokio"))]
            self.trace.parks.push((slept, parked_at.elapsed(), seen));
            match slept {
                Slept::Woke => self.spin.parked(parked_at.elapsed()),
                Slept::TimedOut | Slept::Stopped => {}
            }
            woke = true;
        }
    }

    /// Look at the ring for a spin's budget; whether a record or a bit in `stop` turned up.
    fn spun(&self, deadline: Option<&Until>) -> bool {
        let futex = deadline.and_then(|until| until.futex.as_ref());
        let look = self
            .spin
            .look(futex, || self.reader.pending() || self.local.stopped());
        look.is_found()
    }

    /// `seq`, as a wait loads it to decide on and sleep on.
    fn seen(&mut self) -> u32 {
        #[cfg(test)]
        if let Some(hook) = self.before_seen.as_mut() {
            hook();
        }
        self.local.words().seq()
    }

    /// [`decide`] on the latest look, for a wait that ends at or takes the bits in `honors`.
    fn next(&self, seen: u32, honors: u32) -> Next {
        decide(self.looked, seen, self.local.stop_bits(), honors, || {
            self.reader.pending()
        })
    }

    /// [`Local::cancelled`]: at an interrupt, which it takes, or at [`NOTICE`].
    fn cancelled(&self) -> bool {
        self.local.cancelled()
    }

    /// Report `read` and the losses, record what the look found, and count what `received` is.
    fn settle<V>(
        &mut self,
        received: Result<V, RecvError>,
        died: bool,
        read: u64,
        before: Option<u32>,
    ) -> Result<V, RecvError> {
        let page = &self.control.page;
        // After the copy: a publisher that waits for this `read` writes over the record only then.
        page.read().store(read, Ordering::Release);
        page.lost().store(self.reader.lost(), Ordering::Relaxed);
        self.looked = match &received {
            Err(RecvError::Empty) if self.reader.gave_up() => Looked::GaveUp(before),
            _ => Looked::Exact,
        };
        match &received {
            Ok(_) => self.received += 1,
            Err(RecvError::Decode(_)) => self.decode_errors += 1,
            // Made of the end record alone (`not_a_value`).
            Err(RecvError::Closed(Closed::End | Closed::Status(_))) => self.read_end = true,
            Err(_) => {}
        }
        let result = match received {
            Err(RecvError::Empty) if died => Err(RecvError::Closed(Closed::PublisherDied)),
            other => other,
        };
        self.closing(result)
    }

    /// `result`, with an event for the first [`RecvError::Closed`] only: later receives repeat it.
    fn closing<V>(&mut self, result: Result<V, RecvError>) -> Result<V, RecvError> {
        #[cfg(feature = "tracing")]
        if let Err(RecvError::Closed(why)) = &result {
            if !std::mem::replace(&mut self.told_closed, true) {
                event!(debug, payload = self.type_name.as_str(), why = ?why, "subscription closed");
            }
        }
        result
    }

    /// The publisher's pool as this subscriber mapped it, for tests of the subscription.
    #[cfg(all(
        test,
        not(loom),
        any(target_os = "linux", target_os = "android", target_os = "freebsd")
    ))]
    pub(crate) fn pool(&self) -> Option<&LoadedPool> {
        self.reader.pool().map(PoolReader::pool)
    }

    /// This subscriber's waiting state, for tests that pause or watch a wait.
    #[cfg(all(
        test,
        not(loom),
        any(target_os = "linux", target_os = "android", target_os = "freebsd")
    ))]
    pub(crate) fn local(&self) -> &Arc<Local<Parts>> {
        &self.local
    }

    /// The death recipient of this subscription, for tests that run it on a publisher of this
    /// process, which has none.
    #[cfg(all(
        test,
        not(loom),
        any(target_os = "linux", target_os = "android", target_os = "freebsd")
    ))]
    pub(crate) fn death_notice(&self) -> Died {
        Died {
            local: self.local.clone(),
            dead: self.dead.clone(),
        }
    }

    /// The record of a wait left on the pool, for tests that see it end.
    #[cfg(all(
        test,
        not(loom),
        feature = "tokio",
        any(target_os = "linux", target_os = "android")
    ))]
    pub(crate) fn leftover(&self) -> &Arc<Leftover> {
        &self.leftover
    }
}

impl Subscriber<Bytes> {
    /// This subscriber, vouching for its publisher from now on ([`Trusted`]): its samples deref
    /// to `[u8]` in place, and every copy of a lent value, a sample's or [`recv`](Self::recv)'s,
    /// is a plain memory copy into a buffer not zeroed first.
    ///
    /// The subscription goes on as it was: the same read position, waits and statistics. Values
    /// that came through the ring are copied as before, since the ring lets the publisher write
    /// over a record that is being read; only a slot the pin protects is read in place. There is
    /// no way back: a subscriber that stops vouching subscribes again.
    ///
    /// # Safety
    ///
    /// For as long as the subscription lives, the publisher behind the topic keeps the pin
    /// protocol of plan 15 §6.2: it never writes a slot a subscriber has pinned. An
    /// `rsbinder-topic` [`Publisher`](crate::Publisher) does. Nothing in this process can check
    /// which process published the topic, so the caller answers for it: a process that
    /// subscribes to its own system's service, say, and not one less privileged than itself. A
    /// publisher that breaks the protocol can change the bytes under a live `&[u8]`, which is
    /// undefined behavior.
    ///
    /// ```no_run
    /// use rsbinder_topic::{Bytes, Subscriber, Trusted};
    ///
    /// fn checksum(topic: &rsbinder::SIBinder) -> rsbinder::BinderResult<u32> {
    ///     let subscriber = Subscriber::<Bytes>::builder().subscribe(topic)?;
    ///     // SAFETY: the topic is this system's own service, an rsbinder-topic Publisher.
    ///     let mut subscriber: Subscriber<Bytes, Trusted> = unsafe { subscriber.trust_publisher() };
    ///     let sample = subscriber.recv_sample().expect("a value");
    ///     Ok(sample.iter().map(|&byte| u32::from(byte)).sum())
    /// }
    /// ```
    pub unsafe fn trust_publisher(self) -> Subscriber<Bytes, Trusted> {
        // SAFETY: the caller's word for the publisher, this function's contract.
        unsafe { self.vouched() }
    }
}

impl<T: Payload> Subscriber<T> {
    /// This subscriber as one of `N`, the subscription as it was.
    ///
    /// # Safety
    ///
    /// With `N` [`Trusted`], [`Subscriber::trust_publisher`]'s.
    pub(crate) unsafe fn vouched<N: Trust>(self) -> Subscriber<T, N> {
        let Self {
            _abandon,
            reader,
            control,
            #[cfg(feature = "tokio")]
            reactor,
            local,
            spin,
            looked,
            received,
            decode_errors,
            #[cfg(feature = "tokio")]
            leftover,
            _token,
            _death,
            dead,
            read_end,
            death_ends_ring,
            session,
            ring,
            kind,
            id,
            type_name,
            #[cfg(feature = "tracing")]
            told_closed,
            #[cfg(test)]
            before_seen,
            #[cfg(test)]
            about_to_park,
            #[cfg(all(test, feature = "tokio"))]
            trace,
            _trust,
        } = self;
        Subscriber {
            _abandon,
            reader,
            control,
            #[cfg(feature = "tokio")]
            reactor,
            local,
            spin,
            looked,
            received,
            decode_errors,
            #[cfg(feature = "tokio")]
            leftover,
            _token,
            _death,
            dead,
            read_end,
            death_ends_ring,
            session,
            ring,
            kind,
            id,
            type_name,
            #[cfg(feature = "tracing")]
            told_closed,
            #[cfg(test)]
            before_seen,
            #[cfg(test)]
            about_to_park,
            #[cfg(all(test, feature = "tokio"))]
            trace,
            _trust: PhantomData,
        }
    }
}

impl<M: Trust> Subscriber<Bytes, M> {
    /// The next value where it lies, without waiting: [`try_recv`](Self::try_recv) with no copy
    /// of a value the publisher lent ([`Publisher::loan_slice`](crate::Publisher::loan_slice)).
    ///
    /// The [`Sample`] pins the value's slot until it is dropped, and borrows the subscriber, so
    /// nothing else is received meanwhile. Until then the subscriber has not read the value as a
    /// [`lossless`](crate::PublisherBuilder::lossless) publisher counts it: a publish that waits
    /// for this subscriber waits for the drop. A value that came through the ring is returned in
    /// the subscriber's buffer. The errors are `try_recv`'s; a lent slot the publisher took back
    /// before this call pinned it is a loss of one record, [`RecvError::Lagged`]`(1)`. On a
    /// [`TopicKind::State`] topic the call goes on to the newer value, as
    /// [`try_latest`](Self::try_latest) does, and gives up with [`RecvError::Empty`] at a fifth
    /// value taken back, or when no newer record follows one.
    pub fn try_recv_sample(&mut self) -> Result<Sample<'_, M>, RecvError> {
        let held = self.look_held(false)?;
        Ok(self.sample(held))
    }

    /// The newest value where it lies, without waiting: [`try_latest`](Self::try_latest) with no
    /// copy of a value the publisher lent, as [`try_recv_sample`](Self::try_recv_sample) is.
    ///
    /// The records before the newest are skipped and not reported as lost, lent values among them
    /// too: their slots are not pinned. Until the [`Sample`] of a lent value drops, the subscriber
    /// has read up to the start of its record, so a
    /// [`lossless`](crate::PublisherBuilder::lossless) publisher waits for that record alone, not
    /// for those skipped; a
    /// value that came through the ring is read when the call returns. A lent value taken back
    /// before this call pinned its slot is gone past as `try_latest` goes past one, and the errors
    /// are `try_latest`'s.
    pub fn try_latest_sample(&mut self) -> Result<Sample<'_, M>, RecvError> {
        let held = self.look_held(true)?;
        Ok(self.sample(held))
    }

    /// The next value where it lies, waiting for one: [`try_recv_sample`](Self::try_recv_sample)
    /// after the wait [`recv`](Self::recv) makes.
    pub fn recv_sample(&mut self) -> Result<Sample<'_, M>, RecvError> {
        let held = self.wait_with(None, |subscriber| subscriber.look_held(false))?;
        Ok(self.sample(held))
    }

    /// [`recv_sample`](Self::recv_sample) with a bound: [`RecvError::Timeout`] once `timeout`
    /// passes with no record unread.
    pub fn recv_sample_timeout(&mut self, timeout: Duration) -> Result<Sample<'_, M>, RecvError> {
        let deadline = Instant::now().checked_add(timeout);
        let held = self.wait_with(deadline, |subscriber| subscriber.look_held(false))?;
        Ok(self.sample(held))
    }

    /// [`recv_sample`](Self::recv_sample) for an async caller: the value where it lies, waiting
    /// for one as [`recv_async`](Self::recv_async) waits, on a wait thread or the reactor.
    ///
    /// Cancel-safe, as `recv_async` is: a slot is pinned only by the look that finds its value,
    /// and the future returns the [`Sample`] in that same poll, so a future dropped while it
    /// waits holds no pin and loses no record. The results are `recv_sample`'s, and `recv_async`'s
    /// [`RecvError::Runtime`].
    ///
    /// # Panics
    ///
    /// As `recv_async` does: with [`Wake::Fd`], outside a Tokio runtime or in one whose IO driver
    /// is off.
    #[cfg(feature = "tokio")]
    pub async fn recv_sample_async(&mut self) -> Result<Sample<'_, M>, RecvError> {
        let held = self
            .wait_async_with(|subscriber| subscriber.look_held(false))
            .await?;
        Ok(self.sample(held))
    }

    /// The sample of what the last [`look_held`](Self::look_held) returned.
    pub(crate) fn sample(&self, held: Held) -> Sample<'_, M> {
        self.reader.sample(held, self.control.page.read())
    }

    /// The next value, the newest with `latest`, in the reader's buffer or a slot it pins now.
    pub(crate) fn look_held(&mut self, latest: bool) -> Result<Held, RecvError> {
        if self.local.evicted() {
            self.looked = Looked::Exact;
            return self.closing(Err(RecvError::Closed(Closed::Evicted)));
        }
        let before = self.before_look();
        let died = self.local.died();
        let held = self.reader.take_held(self.reads_latest(latest));
        // A pinned slot is still being read: its record counts as read once the sample drops.
        let read = match held {
            Ok(Held::Slot { at, .. }) => at,
            _ => self.reader.position(),
        };
        self.settle(held, died, read, before)
    }
}

impl<T: Payload, M: Trust> poll::Sealed for Subscriber<T, M> {}

impl<T: Payload, M: Trust> poll::Wait for Subscriber<T, M> {
    fn wait_fd(&self) -> Option<BorrowedFd<'_>> {
        self.local.words().fd.as_ref().map(FdWake::fd)
    }

    fn prepare_wait(&mut self) -> bool {
        assert!(
            self.local.words().fd.is_some(),
            "prepare_wait: a subscription made with `Wake::Futex` has no file descriptor to poll"
        );
        let seen = self.seen();
        let (looked, local, reader) = (self.looked, &self.local, &self.reader);
        #[cfg(test)]
        let hook = &mut self.about_to_park;
        let next = |ends| decide(looked, seen, local.stop_bits(), ends, || reader.pending());
        let unread = || {
            #[cfg(test)]
            if let Some(hook) = hook.as_mut() {
                hook();
            }
            // Bytes a drain left: an edge-triggered poll would not report them, so `disarm` drains.
            local.words().fd.as_ref().is_some_and(FdWake::unread)
        };
        local.prepare_poll(seen, next, unread)
    }

    fn finish_wait(&mut self) {
        assert!(
            self.local.words().fd.is_some(),
            "finish_wait: a subscription made with `Wake::Futex` has no file descriptor to poll"
        );
        self.local.disarm();
    }
}

impl<T: Payload, M: Trust> fmt::Debug for Subscriber<T, M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Subscriber")
            .field("type", &T::type_name())
            .field("trusted", &M::TRUSTED)
            .finish_non_exhaustive()
    }
}

/// Raises `ABANDON` when the subscriber drops: a wait left on the pool lets go of the memory.
struct Abandon {
    local: Arc<Local<Parts>>,
}

impl Drop for Abandon {
    fn drop(&mut self) {
        self.local.raise(ABANDON);
    }
}

/// A [`Wake::Fd`] subscription's fd, registered with the runtime's reactor under a number of its
/// own: a duplicate, so that the caller's registration of [`crate::Wait::wait_fd`] with the same runtime
/// is another one. epoll refuses a second registration of one fd number (`EEXIST`); a kqueue
/// keeps one for both, and the later `EV_ADD` or the caller's `EV_DELETE` would take it from this
/// one.
#[cfg(feature = "tokio")]
struct Reactor(AsyncFd<OwnedFd>);

#[cfg(feature = "tokio")]
impl Reactor {
    fn new(local: &Local<Parts>) -> std::io::Result<Self> {
        let fd = local.words().fd.as_ref().map(FdWake::fd);
        let fd = fd.expect("a `Wake::Fd` subscription waits on the reactor");
        let fd = fd.try_clone_to_owned()?;
        // SAFETY: the `AsyncFd` owns `fd` and closes it only when dropped, after deregistering it.
        let registered = unsafe { AsyncFd::register_with_interest(fd, Interest::READABLE) };
        Ok(Self(registered?))
    }

    /// Until the fd is readable; its readiness is cleared: a drain that leaves bytes sets `unread`.
    async fn readable(&self) -> std::io::Result<()> {
        std::future::poll_fn(|cx| match self.0.poll_read_ready(cx) {
            Poll::Ready(Ok(mut ready)) => {
                ready.clear_ready();
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(error)) => Poll::Ready(Err(error)),
            Poll::Pending => Poll::Pending,
        })
        .await
    }
}

/// One `Pending`, woken at once: lets the runtime run timers, so a `timeout` around it can fire.
#[cfg(feature = "tokio")]
async fn yield_once() {
    let mut yielded = false;
    std::future::poll_fn(|cx| {
        if yielded {
            return Poll::Ready(());
        }
        yielded = true;
        cx.waker().wake_by_ref();
        Poll::Pending
    })
    .await
}

/// Ends a [`Subscriber`]'s wait from another thread; made by
/// [`Subscriber::interrupter`].
///
/// A receive that waits returns [`RecvError::Cancelled`]: the one waiting when
/// [`interrupt`](Self::interrupt) is called, or else the next one to wait. A receive that finds a
/// record does not wait and does not consume the interrupt. With [`Wake::Fd`] a poll
/// ([`Wait`](crate::Wait)) returns for it too and leaves it to that receive: the next
/// [`prepare_wait`](crate::Wait::prepare_wait) before such a receive returns `false`, and the
/// interrupt's wake ends the poll in progress or, landing after that poll drained the fd, a later
/// one at once. One interrupt makes at most two calls of [`wait_any`](crate::wait_any) return,
/// three for a `NamedSubscriber`, as `wait_any` counts. The subscription goes on either way.
#[derive(Clone)]
pub struct Interrupter {
    target: Target,
}

/// What an [`Interrupter`] ends the wait of.
#[derive(Clone)]
enum Target {
    Subscriber(Weak<Local<Parts>>),
    Named(Weak<dyn Interrupt>),
}

/// A subscriber whose waits an [`Interrupter`] ends.
pub(crate) trait Interrupt: Send + Sync {
    fn interrupt(&self);
}

impl Interrupter {
    pub(crate) fn named(named: Weak<dyn Interrupt>) -> Self {
        Self {
            target: Target::Named(named),
        }
    }

    /// End the wait in progress, or the next one. Returns once that wait is out of its sleep, or
    /// at once when none sleeps; does nothing after the subscriber has been dropped. With
    /// [`Wake::Fd`] it returns, while a wait sleeps or polls, once a wake is queued on the socket
    /// or the socket is found shut down, which the wait reads as an end of file, and the wait may
    /// still be polling; or once the wait is out, or a `prepare_wait` returned `false` for the
    /// interrupt. With none, it sends nothing: the next wait sees the interrupt as it starts.
    ///
    /// The call blocks until the waiting thread has run: with [`Wake::Futex`] it wakes the wait,
    /// yields, and wakes again a sleep apart (50 µs, doubling up to 1 ms) for as long as the wait
    /// stays asleep. A waiter that cannot be scheduled, such as one stopped alone under a
    /// debugger, keeps it in that loop. Because the loop sleeps, it gives the core up even when
    /// the caller is a real-time thread and the waiter shares its core at a lower priority.
    pub fn interrupt(&self) {
        match &self.target {
            Target::Subscriber(local) => {
                if let Some(local) = local.upgrade() {
                    local.raise(INTERRUPTED);
                }
            }
            Target::Named(named) => {
                if let Some(named) = named.upgrade() {
                    named.interrupt();
                }
            }
        }
    }

    /// End the wait in progress, or the next one, for the name layer of a `NamedSubscriber` to
    /// look at its state, as another publisher taking the name or an interrupt makes it: with
    /// [`NOTICE`], a bit apart from the caller's interrupts, which the name layer clears. Does
    /// nothing to a `NamedSubscriber`'s own.
    pub(crate) fn notice(&self) {
        if let Target::Subscriber(local) = &self.target {
            if let Some(local) = local.upgrade() {
                local.raise(NOTICE);
            }
        }
    }

    /// `interrupt`, and the wakes it tried, those that failed included.
    #[cfg(all(
        test,
        not(loom),
        any(target_os = "linux", target_os = "android", target_os = "freebsd")
    ))]
    pub(crate) fn interrupt_counting(&self) -> usize {
        match &self.target {
            Target::Subscriber(local) => {
                local.upgrade().map_or(0, |local| local.raise(INTERRUPTED))
            }
            Target::Named(_) => {
                self.interrupt();
                0
            }
        }
    }
}

impl fmt::Debug for Interrupter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Interrupter").finish_non_exhaustive()
    }
}

/// SUB6 and SUB7: the reply's version and descriptor, then the topic memory it names, mapped.
fn map_endpoint(endpoint: &TopicEndpoint, max_ring: usize) -> BinderResult<(Loaded, RingId)> {
    if endpoint.version != VERSION as i32 {
        return Err(refuse(ERROR_VERSION, "publisher of another layout version"));
    }
    let bad_value = || Status::from(StatusCode::BadValue);
    if endpoint.headerOffset != HEADER_OFFSET as i32 {
        return Err(bad_value());
    }
    let ring = Descriptor::try_from(&endpoint.ring)?;
    let [fd] = ring.fds.as_slice() else {
        return Err(bad_value());
    };
    if ring.quantum != 1 {
        return Err(bad_value());
    }
    let memory = layout::map_topic(fd.as_fd(), max_ring).map_err(status_of)?;
    if ring.grantors != layout::grantors(memory.capacity()) {
        return Err(bad_value());
    }
    let stat = rustix::fs::fstat(fd.as_fd())
        .map_err(|errno| StatusCode::from(std::io::Error::from(errno)))?;
    Ok((memory, (stat.st_dev as u64, stat.st_ino as u64)))
}

/// Map the pool an endpoint names, no larger than `max_pool`.
fn map_pool(pool: &Pool, max_pool: usize) -> BinderResult<LoadedPool> {
    let (Ok(slots), Ok(slot_bytes)) = (u32::try_from(pool.slots), u32::try_from(pool.slotBytes))
    else {
        return Err(StatusCode::BadValue.into());
    };
    let memory = pool.memory.as_ref().ok_or(StatusCode::UnexpectedNull)?;
    layout::map_pool(memory.as_fd(), slots, slot_bytes, max_pool).map_err(status_of)
}
