// Copyright 2026 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The sending end of a topic, and the subscription call it answers (plan 15 §5.1a, §5.4a).
//!
//! A subscription is taken in this order, the steps PUB1–PUB7 of the plan. The application's own
//! `ITopic`, if it has one, checks the caller (PUB1). [`Acceptor::accept`] then checks the
//! request, takes the wake socket of a subscription woken through an fd, maps the control page,
//! duplicates the topic's fd and links to the token's death (PUB2–PUB5), all outside the
//! publisher's lock; under it, it takes out the subscriptions that ended, refuses or adds this
//! one, and reads where it starts (PUB6). Nothing after that can fail on this side (PUB7), so a
//! subscription in the list is one whose subscriber got the reply or will learn that it did not.

use std::fmt;
use std::os::fd::{AsFd, OwnedFd};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use rsbinder::{
    BinderResult, CallingContext, DumpWriter, ExceptionCode, Interface, ParcelFileDescriptor,
    SIBinder, Status, StatusCode, Strong,
};

use crate::aidl::ISubscription::ISubscription;
use crate::aidl::ITopic::{
    BnTopic, ITopic, ERROR_CLOSED, ERROR_FULL, ERROR_VERSION, FLAG_UNWAITED, WAKE_FD, WAKE_FUTEX,
};
use crate::aidl::Pool::Pool;
use crate::aidl::SubscribeRequest::SubscribeRequest;
use crate::aidl::SubscriberStatus::SubscriberStatus;
use crate::aidl::TopicEndpoint::TopicEndpoint;
use crate::aidl::TopicStatus::TopicStatus;
use crate::connect::{asked_here, policy_status, refuse, status_of};
use crate::layout::{self, ControlView, Stored, HEADER_OFFSET, VERSION};
use crate::link::{Dead, Forget, Link};
use crate::pool::LentSlot;
use crate::pool::MAX_PINS;
use crate::publish::{may_inspect, Authorize, Spec};
use crate::publish::{PoolFd, TypedWriter};
use crate::resolve::{Advertisement, Resolver};
#[cfg(feature = "tracing")]
use crate::trace::event;
use crate::{wake, Bytes, Payload, PublishError, PublisherStats, Subscribers, TopicKind};

/// The sending end of a topic of `T`: it writes values into the topic's memory and takes
/// subscriptions to it.
///
/// A builder makes it: [`events`](Self::events) or [`state`](Self::state). A publish never waits
/// for a subscriber, unless the topic is [`lossless`](crate::PublisherBuilder::lossless). When the
/// ring is full the oldest records are overwritten, and on an event topic a subscriber that had
/// not read them is told how many it lost. Any thread may publish (`publish` takes `&self`): share
/// the publisher in an `Arc` to publish from several.
///
/// Subscribers reach the topic through a binder: [`as_binder`](Self::as_binder), which takes
/// every subscription the topic has room for, or an `ITopic` of the
/// application's own that checks the caller first and hands the request to an
/// [`acceptor`](Self::acceptor). Register the binder with the service manager, or return it from
/// a method of another interface as an `IBinder`. Neither holds the publisher: dropping the
/// publisher ends the topic even while the service manager or a subscriber still holds the
/// binder, and later subscriptions are refused with [`ITopic::ERROR_CLOSED`].
///
/// Dropping the publisher, like [`close`](Self::close), writes the topic's end record: a
/// subscriber of an event topic receives every record before it, one of a state topic only the
/// newest value it has not returned, with earlier ones skipped and not counted, and then
/// [`Closed::End`](crate::Closed::End). A publisher whose process dies writes nothing; its
/// subscribers learn of it through binder and read what was written before, as
/// [`Closed::PublisherDied`](crate::Closed::PublisherDied) says.
///
/// [`ITopic::ERROR_CLOSED`]: crate::aidl::ITopic::ERROR_CLOSED
#[must_use = "dropping the publisher ends the topic at once: it writes the end record"]
pub struct Publisher<T: Payload> {
    shared: Arc<Shared<T>>,
    binder: SIBinder,
    /// The name the publisher holds, dropped before the end record.
    advertised: Mutex<Option<Held>>,
    /// One advertise at a time: two that skip no resolver call would drop the one entry they share.
    advertising: Mutex<()>,
}

/// A name a resolver gave: what to, where, and the advertisement that takes it back.
struct Held {
    name: String,
    binder: SIBinder,
    host: Option<SIBinder>,
    _advertisement: Advertisement,
}

/// What the publisher, the acceptors and the death notifications share.
struct Shared<T> {
    writer: TypedWriter<T, Stored>,
    /// The topic memory, duplicated into every reply.
    fd: OwnedFd,
    /// The pool memory, duplicated into every reply, for a topic that lends slots.
    pool: Option<PoolFd>,
    capacity: u64,
    kind: TopicKind,
    max_subscribers: usize,
    max_per_uid: usize,
    authorize: Option<Authorize>,
    inspect: Option<Authorize>,
    lossless: bool,
    /// Writes one dump of this topic at a time; every acceptor of the topic has it.
    dumps: Arc<DumpWriter>,
}

impl<T: Payload + 'static> Publisher<T> {
    /// Make a topic with `spec`: the last call of a [`PublisherBuilder`](crate::PublisherBuilder).
    pub(crate) fn from_spec(spec: &Spec) -> BinderResult<Self> {
        if T::type_name().is_empty() {
            return Err(Status::from((
                ExceptionCode::IllegalArgument,
                "the empty type name is a subscriber's of any type, and no publisher's",
            )));
        }
        let (fd, pool, writer) = TypedWriter::create(spec).map_err(policy_status)?;
        let capacity = writer.lock().writer.capacity();
        let shared = Arc::new(Shared {
            writer,
            fd,
            pool,
            capacity,
            kind: spec.kind,
            max_subscribers: spec.max_subscribers,
            max_per_uid: spec.max_per_uid,
            authorize: spec.authorize.clone(),
            inspect: spec.inspect.clone(),
            lossless: spec.backpressure.is_some(),
            dumps: Arc::default(),
        });
        let acceptor = Acceptor {
            topic: Arc::downgrade(&shared) as Weak<dyn Accept>,
            dumps: Arc::clone(&shared.dumps),
        };
        let binder = BnTopic::new_binder(Service { acceptor }).as_binder();
        Ok(Self {
            shared,
            binder,
            advertised: Mutex::new(None),
            advertising: Mutex::new(()),
        })
    }

    /// Give `name` to this topic through `resolver`, for
    /// [`NamedSubscriber`](crate::NamedSubscriber)s of the name to find: the service manager
    /// with [`ServiceManager`](crate::ServiceManager). A topic made and published to first
    /// has what a subscriber starting at [`Start::Newest`](crate::Start::Newest) or
    /// [`Start::Oldest`](crate::Start::Oldest) reads before anyone can find it. A call through
    /// the resolver of a registry host that was started again gives the name again (plan 15 D8),
    /// keeping the subscribers already connected.
    ///
    /// The name follows the resolver's rules: for the service manager, those of a service name,
    /// and a name it refuses, or a caller it does not let add a service, fails here. Who may
    /// subscribe is [`PublisherBuilder::authorize`](crate::PublisherBuilder::authorize). The
    /// publisher holds the [`Advertisement`] the resolver returns and drops it in
    /// [`close`](Self::close), or as it drops, before it writes the end record. A resolver that
    /// takes the name back then has, by the time a subscriber reads the end, been told to. The
    /// service manager does not take a name back: it stays registered until the process ends,
    /// and a subscriber that reaches it after the publisher is dropped is refused with
    /// [`ITopic::ERROR_CLOSED`] and waits for the next registration of the name.
    ///
    /// The publisher holds one name. The advertisement it held before is dropped once the
    /// resolver has given this one, so the name moves without a gap. When `resolver` has a
    /// [`host`](Resolver::host), it is the one the publisher's name is held on, and `name` and
    /// the binder advertised are the ones the publisher holds, the resolver is not asked again
    /// (a registry keeps one entry for the same name and binder, which the drop of the earlier
    /// advertisement would take back); a resolver whose `host` is `None` is asked every time.
    /// Calls on one publisher run one at a time, each after the resolver call of the one before
    /// it, so two calls from different threads for the same name, binder and host ask the
    /// resolver once.
    ///
    /// [`ITopic::ERROR_CLOSED`] once the publisher is closed: the call never gives the name of a
    /// topic whose end record is written, and a close during the call takes the new name back.
    /// The resolver's error otherwise, and the publisher keeps the name it held.
    ///
    /// [`ITopic::ERROR_CLOSED`]: crate::aidl::ITopic::ERROR_CLOSED
    pub fn advertise_on(&self, name: &str, resolver: &dyn Resolver) -> BinderResult<()> {
        self.advertise_binder_on(name, self.as_binder(), resolver)
    }

    /// [`advertise_on`](Self::advertise_on) with `binder` in place of the publisher's own: an
    /// `ITopic` of the application's own that decides who may subscribe and hands the rest to
    /// [`acceptor`](Self::acceptor).
    pub fn advertise_binder_on(
        &self,
        name: &str,
        binder: SIBinder,
        resolver: &dyn Resolver,
    ) -> BinderResult<()> {
        // `close` does not take it, so a resolver call here holds up no close.
        let _serial = self
            .advertising
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let host = resolver.host();
        let closed = || refuse(ERROR_CLOSED, "the publisher has been closed");
        {
            let held = self.lock_advertised();
            if self.shared.writer.lock().writer.ended() {
                return Err(closed());
            }
            let same = held.as_ref().is_some_and(|held| {
                host.is_some() && held.host == host && held.name == name && held.binder == binder
            });
            if same {
                return Ok(());
            }
        }
        // Not under the lock: `close` holds it through the end record, which may wait.
        let advertisement = resolver.advertise(name, binder.clone())?;
        let new = Held {
            name: name.to_owned(),
            binder,
            host,
            _advertisement: advertisement,
        };
        let mut held = self.lock_advertised();
        if self.shared.writer.lock().writer.ended() {
            drop(held);
            drop(new);
            return Err(closed());
        }
        let old = held.replace(new);
        drop(held);
        drop(old);
        Ok(())
    }

    fn lock_advertised(&self) -> std::sync::MutexGuard<'_, Option<Held>> {
        self.advertised
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

impl<T: Payload + 'static> Publisher<T> {
    /// Write `value` as one record. It is encoded before the publisher's lock is taken.
    pub fn publish(&self, value: &T) -> Result<(), PublishError> {
        self.shared.writer.publish(value)
    }

    /// Write each value as one record, all of them or, on any error, none; the count written.
    ///
    /// Every value is encoded first, outside the publisher's lock, then the records are written
    /// under one lock and announced to the subscribers once.
    pub fn publish_all<'a, I>(&self, values: I) -> Result<usize, PublishError>
    where
        T: 'a,
        I: IntoIterator<Item = &'a T>,
    {
        self.shared.writer.publish_all(values)
    }

    /// The futex wakes the topic has sent.
    #[cfg(all(
        test,
        not(loom),
        any(target_os = "linux", target_os = "android", target_os = "freebsd")
    ))]
    pub(crate) fn wakes(&self) -> u64 {
        self.shared.writer.wakes()
    }

    /// The wake bytes the topic has sent.
    #[cfg(all(
        test,
        not(loom),
        any(target_os = "linux", target_os = "android", target_os = "freebsd")
    ))]
    pub(crate) fn sends(&self) -> u64 {
        self.shared.writer.sends()
    }

    /// Run `pause` in every commit between its `seq` bump and its look at the subscribers.
    #[cfg(all(test, not(loom), any(target_os = "linux", target_os = "android")))]
    pub(crate) fn pause_after_bump(&self, pause: Box<dyn FnMut() + Send>) {
        self.shared.writer.lock().after_bump = Some(pause);
    }

    /// Run `f` with the topic's lock held, as a publish that waits for room holds it; the guard's
    /// plain drop lets it go, as `give_back` and an early return do.
    #[cfg(all(
        test,
        any(target_os = "linux", target_os = "android", target_os = "freebsd")
    ))]
    pub(crate) fn with_lock<R>(&self, f: impl FnOnce() -> R) -> R {
        let _state = self.shared.writer.lock();
        f()
    }

    /// Run `pause` under the lock in a thread's wait for the list, after a look found no change.
    #[cfg(all(
        test,
        not(loom),
        any(target_os = "linux", target_os = "android", target_os = "freebsd")
    ))]
    pub(crate) fn pause_after_list_look(&self, pause: Box<dyn FnMut() + Send>) {
        self.shared.writer.lock().after_list_look = Some(pause);
    }

    /// Sleeps a thread's wait for the list began; one counted holds the lock a change's count
    /// takes until it sleeps.
    #[cfg(all(
        test,
        any(target_os = "linux", target_os = "android", target_os = "freebsd")
    ))]
    pub(crate) fn list_sleeps(&self) -> usize {
        let sleeps = &self.shared.writer.list_sleeps;
        sleeps.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Take a wait in `state` as woken already in every subscription.
    #[cfg(all(
        test,
        not(loom),
        any(target_os = "linux", target_os = "android", target_os = "freebsd")
    ))]
    pub(crate) fn take_as_woken(&self, state: u32) {
        self.shared.writer.lock().links.take_as_woken(state);
    }

    /// What the topic has published, and each subscription it holds after taking out those that
    /// ended: who made it and what its control page reports (plan 15 §5.9a).
    pub fn stats(&self) -> PublisherStats {
        let mut stats = self.shared.writer.stats();
        stats.advertised = self.lock_advertised().is_some();
        stats
    }

    /// Whether the topic's end record is written.
    pub(crate) fn is_closed(&self) -> bool {
        self.shared.writer.lock().writer.ended()
    }

    /// The kind the topic was made as: [`Publisher::events`] or [`Publisher::state`].
    pub fn topic_kind(&self) -> TopicKind {
        self.shared.kind
    }

    /// The subscriptions the topic holds, after taking out those that ended.
    ///
    /// For skipping the work of a value no one would receive; it changes as subscribers come
    /// and go.
    pub fn subscriber_count(&self) -> usize {
        let mut state = self.shared.writer.lock();
        let gone = state.links.prune();
        let count = state.links.len();
        self.shared.writer.unlock(state, gone);
        count
    }

    /// The subscriptions the topic holds now, after taking out those that ended, and the
    /// generation of the list: the `seen` of a first [`wait_subscribers`](Self::wait_subscribers).
    pub fn subscribers(&self) -> Subscribers {
        self.shared.writer.subscribers()
    }

    /// Wait until the list of subscriptions is no longer at generation `seen`, or `timeout`
    /// passes, then the list as it is: for a publisher that starts work when the first
    /// subscriber comes and stops it when the last goes, without asking over and over.
    ///
    /// It returns at once when the list has changed since `seen` was read. Changes that land
    /// between two calls are not lost: the next call sees the list as they left it. With
    /// `timeout` passed it returns the list unchanged, its generation still `seen`.
    ///
    /// ```no_run
    /// use std::time::Duration;
    /// use rsbinder_topic::{Bytes, Publisher};
    ///
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let publisher = Publisher::<Bytes>::events().build()?;
    /// let mut now = publisher.subscribers();
    /// loop {
    ///     if now.count > 0 {
    ///         // Turn the sensor on, publish while someone listens.
    ///     } else {
    ///         // Turn it off.
    ///     }
    ///     now = publisher.wait_subscribers(now.generation, Some(Duration::from_secs(1)));
    /// }
    /// # }
    /// ```
    ///
    /// A subscriber of this crate tells the publisher when it drops its subscription, which
    /// wakes this wait. One that does not (an `rsbinder-topic` 0.1 subscriber, or a process that
    /// leaves its subscription without dropping it) is seen when the topic next checks: at the
    /// next publish, or when this wait starts or times out. A wait without a timeout learns of
    /// such a drop at the next publish only. A subscriber process that dies is seen at once.
    ///
    /// The wait takes the topic's lock to look, which a publish on a
    /// [`lossless`](crate::PublisherBuilder::lossless) topic holds while it waits for room.
    pub fn wait_subscribers(&self, seen: u64, timeout: Option<Duration>) -> Subscribers {
        let deadline = timeout.and_then(|timeout| Instant::now().checked_add(timeout));
        self.shared.writer.wait_subscribers(seen, deadline)
    }

    /// [`wait_subscribers`](Self::wait_subscribers) for a future, without a timeout: wrap it in
    /// `tokio::time::timeout` for one. Dropping the future ends the wait and leaves nothing
    /// behind.
    ///
    /// Each look takes the topic's lock on the thread that polls the future; a publish on a
    /// [`lossless`](crate::PublisherBuilder::lossless) topic holds it while it waits for room.
    #[cfg(feature = "tokio")]
    pub async fn wait_subscribers_async(&self, seen: u64) -> Subscribers {
        self.shared.writer.wait_subscribers_async(seen).await
    }

    /// End the topic without an error: subscribers receive the records before it, or on a state
    /// topic the newest value not yet returned, then [`Closed::End`](crate::Closed::End). Later
    /// publishes are [`PublishError::Closed`] and later subscriptions are refused with
    /// [`ITopic::ERROR_CLOSED`]. Closing again does nothing; dropping the publisher closes it so.
    ///
    /// A name the publisher holds ([`advertise_on`](Self::advertise_on)) is taken back first, as
    /// its resolver does it: the service manager does not.
    ///
    /// On a [`lossless`](crate::PublisherBuilder::lossless) topic the end record waits for room
    /// as a value does, so this call, and dropping the publisher, can take up to its timeout.
    ///
    /// [`ITopic::ERROR_CLOSED`]: crate::aidl::ITopic::ERROR_CLOSED
    pub fn close(&self) {
        self.close_with(&Status::ok());
    }

    /// [`close`](Self::close) with `status`: subscribers receive what `close` leaves them, then
    /// [`Closed::Status`](crate::Closed::Status) with this status, or
    /// [`Closed::End`](crate::Closed::End) for an ok one, as `close` gives.
    ///
    /// The status's message is cut to 1 KiB.
    pub fn close_with(&self, status: &Status) {
        // Held through the end record: a second `close` writes none before the name is taken back.
        let mut advertised = self.lock_advertised();
        drop(advertised.take());
        self.shared.writer.close(status);
    }

    /// A handle for an `ITopic` of the application's own, which decides who may subscribe.
    pub fn acceptor(&self) -> Acceptor {
        Acceptor {
            topic: Arc::downgrade(&self.shared) as Weak<dyn Accept>,
            dumps: Arc::clone(&self.shared.dumps),
        }
    }

    /// An `ITopic` binder that takes every subscription the topic has room for.
    ///
    /// The same binder every time. It refers to the publisher without keeping it.
    pub fn as_binder(&self) -> SIBinder {
        self.binder.clone()
    }

    /// Bytes of the topic's ring: what its builder worked out from
    /// [`max_value_bytes`](crate::PublisherBuilder::max_value_bytes) and the records to keep, or
    /// set with [`ring_bytes`](crate::PublisherBuilder::ring_bytes), rounded up to a multiple of 8.
    pub fn ring_bytes(&self) -> usize {
        usize::try_from(self.shared.capacity).unwrap_or(usize::MAX)
    }
}

impl Publisher<Bytes> {
    /// A slot of the topic's pool to write a value of `len` bytes into, published by
    /// [`LoanMut::publish`] without a copy through the ring (plan 15 §6).
    ///
    /// The slot holds whatever it held before: write all `len` bytes. A subscriber receives the
    /// value as it receives a [`Bytes`] published with [`publish`](Self::publish), and the two
    /// mix on one topic. Taking a loan takes the topic's lock once.
    ///
    /// Unless the topic is [`lossless`](crate::PublisherBuilder::lossless) nothing waits for a
    /// subscriber. If it is, the loan waits for a slot that every subscriber has read past and no
    /// [`Sample`](crate::Sample) holds, and past the timeout takes out the subscribers furthest
    /// behind, one at a time, until there is one; a sample that a subscriber taken out holds
    /// keeps its slot.
    ///
    /// [`PublishError::NoPool`] for a topic made without
    /// [`lend`](crate::PublisherBuilder::lend), [`PublishError::TooLarge`] past its slot's bytes,
    /// [`PublishError::TooManyLoans`] while
    /// [`max_loans`](crate::PublisherBuilder::max_loans) loans are held,
    /// [`PublishError::Closed`] once the topic is closed.
    ///
    /// ```no_run
    /// use rsbinder_topic::{Bytes, Publisher};
    ///
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let publisher = Publisher::<Bytes>::events()
    ///     .max_subscribers(4)
    ///     .lend(1 << 20)
    ///     .build()?;
    /// let mut frame = publisher.loan_slice(640 * 480)?;
    /// frame.fill(0x80);
    /// frame.publish()?;
    /// # Ok(()) }
    /// ```
    pub fn loan_slice(&self, len: usize) -> Result<LoanMut<'_>, PublishError> {
        let slot = self.shared.writer.lend(len)?;
        Ok(LoanMut {
            writer: &self.shared.writer,
            slot: Some(slot),
        })
    }
}

/// A slot of a topic's pool, lent for one value: [`Publisher::loan_slice`].
///
/// It dereferences to the value's bytes. [`publish`](Self::publish) hands it to the subscribers;
/// dropping it unpublished gives the slot back. No subscriber reads the slot while it is lent.
///
/// A loan is `Send` (not `Sync`): it may be published or dropped on another thread than the one
/// that took it, and a future that holds one across an `.await` can be given to
/// `tokio::spawn`.
///
/// **The calls block.** On a [`lossless`](crate::PublisherBuilder::lossless) topic,
/// [`Publisher::loan_slice`] waits for a free slot and [`publish`](Self::publish) for room in the
/// ring, each up to the topic's timeout, holding the topic's lock, which
/// blocks the thread they run on; on an async executor, that is one of its worker threads.
/// Dropping the loan takes the same lock, so it waits behind a call that holds it. In async code
/// with backpressure, make these calls where blocking is allowed, as `tokio::task::spawn_blocking`
/// or `tokio::task::block_in_place` gives.
#[must_use = "dropping the loan gives the slot back unpublished; call `publish`"]
pub struct LoanMut<'a> {
    writer: &'a TypedWriter<Bytes, Stored>,
    /// `None` once published.
    slot: Option<LentSlot>,
}

impl LoanMut<'_> {
    /// Publish the value: one record of 24 bytes in the ring names the slot, and the subscribers
    /// waiting are woken as for [`Publisher::publish`]. [`PublishError::Closed`] once the topic
    /// is closed, and the slot goes back.
    pub fn publish(mut self) -> Result<(), PublishError> {
        let slot = self.slot.take().expect("a loan is published once");
        self.writer.publish_loan(slot)
    }

    /// The number of the slot lent, for tests of which one the pool chose.
    #[cfg(all(
        test,
        not(loom),
        any(target_os = "linux", target_os = "android", target_os = "freebsd")
    ))]
    pub(crate) fn slot(&self) -> u32 {
        self.slot.as_ref().expect("held until published").slot()
    }
}

impl std::ops::Deref for LoanMut<'_> {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        self.slot.as_ref().expect("held until published").bytes()
    }
}

impl std::ops::DerefMut for LoanMut<'_> {
    fn deref_mut(&mut self) -> &mut [u8] {
        self.slot
            .as_mut()
            .expect("held until published")
            .bytes_mut()
    }
}

impl Drop for LoanMut<'_> {
    fn drop(&mut self) {
        if let Some(slot) = self.slot.take() {
            self.writer.give_back(slot);
        }
    }
}

impl fmt::Debug for LoanMut<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoanMut")
            .field("len", &self.len())
            .finish_non_exhaustive()
    }
}

impl<T: Payload> Drop for Publisher<T> {
    fn drop(&mut self) {
        let advertised = self
            .advertised
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        drop(advertised.take());
        self.shared.writer.close(&Status::ok());
    }
}

impl<T: Payload> fmt::Debug for Publisher<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Publisher")
            .field("type", &T::type_name())
            .finish_non_exhaustive()
    }
}

/// Takes subscriptions to one [`Publisher`] on behalf of an `ITopic` the application implements.
///
/// A check of the caller alone needs none of this:
/// [`PublisherBuilder::authorize`](crate::PublisherBuilder::authorize) runs it in the publisher's
/// own binder. Implement [`ITopic`](crate::aidl::ITopic::ITopic) only for work of the
/// application's own around a subscription. Its `subscribe` may check the caller with
/// `rsbinder::CallingContext` (uid, pid, SELinux context), return an `EX_SECURITY` status to
/// refuse, and call [`accept`](Self::accept) to admit; every other method hands over to the
/// acceptor's method of the same name. `ITopic` gains methods as the crate does, and each one has
/// its counterpart here.
///
/// ```no_run
/// use rsbinder::{BinderResult, CallingContext, ExceptionCode, Status};
/// use rsbinder_topic::aidl::ITopic::{BnTopic, ITopic};
/// use rsbinder_topic::aidl::SubscribeRequest::SubscribeRequest;
/// use rsbinder_topic::aidl::TopicEndpoint::TopicEndpoint;
/// use rsbinder_topic::aidl::TopicStatus::TopicStatus;
/// use rsbinder_topic::{Acceptor, Bytes, Publisher};
///
/// struct Guarded {
///     acceptor: Acceptor,
/// }
///
/// impl rsbinder::Interface for Guarded {
///     fn dump_fd(&self, fd: std::os::fd::OwnedFd, args: &[String]) -> rsbinder::Result<()> {
///         self.acceptor.dump_fd(fd, args)
///     }
/// }
///
/// impl ITopic for Guarded {
///     fn r#subscribe(&self, request: &SubscribeRequest) -> BinderResult<TopicEndpoint> {
///         if CallingContext::current().uid != 1000 {
///             return Err(Status::from(ExceptionCode::Security));
///         }
///         self.acceptor.accept(request)
///     }
///
///     fn r#unsubscribed(&self) -> BinderResult<()> {
///         self.acceptor.unsubscribed();
///         Ok(())
///     }
///
///     fn r#status(&self) -> BinderResult<TopicStatus> {
///         self.acceptor.status()
///     }
/// }
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let publisher = Publisher::<Bytes>::events().build()?;
/// let topic = BnTopic::new_binder(Guarded { acceptor: publisher.acceptor() });
/// // Register `topic.as_binder()`, then publish.
/// # Ok(()) }
/// ```
///
/// The acceptor refers to the publisher without keeping it: once the publisher is dropped,
/// `accept` refuses with [`ITopic::ERROR_CLOSED`].
///
/// [`ITopic::ERROR_CLOSED`]: crate::aidl::ITopic::ERROR_CLOSED
#[derive(Clone)]
pub struct Acceptor {
    topic: Weak<dyn Accept>,
    /// The topic's; kept with the publisher dropped, to write that it is.
    dumps: Arc<DumpWriter>,
}

impl Acceptor {
    /// Take the subscription `request` asks for, or say why not.
    ///
    /// Refusals: `EX_SECURITY` when the topic's
    /// [`authorize`](crate::PublisherBuilder::authorize) does not admit the caller,
    /// checked first; [`ITopic::ERROR_VERSION`] for another layout version; `BadType` when the
    /// request names another payload type (the empty name, [`AnyType`](crate::AnyType)'s, names
    /// any); `UnexpectedNull` for a null `token` or `control`;
    /// `BadValue` for a token of this process that came through binder (its death would say
    /// nothing about the caller) or that is not an `ISubscription`, a pin count other than 0 or 1,
    /// a `wake` that is neither [`ITopic::WAKE_FUTEX`] nor [`ITopic::WAKE_FD`], a `wakeFd` that is
    /// not a unix stream socket for `WAKE_FD` or not null for `WAKE_FUTEX`, `WAKE_FUTEX` on a
    /// system where a subscriber cannot sleep on a word of its read-only mapping (FreeBSD; this
    /// crate's subscribers there ask for `WAKE_FD`), or a control page
    /// that is not a sealed memfd of the size, magic, version and pin count the request states;
    /// [`ITopic::ERROR_FULL`] when the publisher holds as many subscriptions as its builder's
    /// [`max_subscribers`](crate::PublisherBuilder::max_subscribers) allows in all, or
    /// [`max_per_uid`](crate::PublisherBuilder::max_per_uid) from the caller's uid;
    /// [`ITopic::ERROR_CLOSED`] once the publisher is closed or dropped; `DeadObject` when the
    /// caller died during the call.
    ///
    /// A token of a third process cannot be told from the caller's own: its subscription lasts
    /// until that process dies or the publisher does, and
    /// [`max_per_uid`](crate::PublisherBuilder::max_per_uid) bounds how many a caller holds that
    /// way.
    ///
    /// Call it from the handler of the subscription call, on the thread the call arrived on,
    /// with the `request` the handler was given: the uid it counts against `max_per_uid` is
    /// that call's, and a subscriber of this process is recognized by the thread its call is
    /// made on and by the request it made, not a copy. A call back into this process that a
    /// remote `ITopic` makes while this thread waits for it runs on this thread too; its request
    /// is a copy, so a token of this process in it is refused.
    ///
    /// On another thread — one the handler spawned, a task of a runtime — there is no caller
    /// to read ([`rsbinder::calling_caller`] is `None`), and this process would stand in for
    /// it before `authorize` and `max_per_uid`. Such a call is refused with `EX_SECURITY`:
    /// where `authorize` is set before anything else, otherwise once the request is found
    /// well formed.
    ///
    /// [`ITopic::ERROR_VERSION`]: crate::aidl::ITopic::ERROR_VERSION
    /// [`ITopic::ERROR_FULL`]: crate::aidl::ITopic::ERROR_FULL
    /// [`ITopic::ERROR_CLOSED`]: crate::aidl::ITopic::ERROR_CLOSED
    /// [`ITopic::WAKE_FUTEX`]: crate::aidl::ITopic::WAKE_FUTEX
    /// [`ITopic::WAKE_FD`]: crate::aidl::ITopic::WAKE_FD
    pub fn accept(&self, request: &SubscribeRequest) -> BinderResult<TopicEndpoint> {
        match self.topic.upgrade() {
            Some(topic) => topic.accept(request),
            None => Err(refuse(ERROR_CLOSED, "the publisher has been dropped")),
        }
    }

    /// Answer [`ITopic::unsubscribed`]: take out the subscriptions whose subscriber dropped
    /// them, so that [`Publisher::wait_subscribers`] sees it now. An `ITopic` of the
    /// application's own calls it from its `unsubscribed`, for any caller: it takes out only
    /// subscriptions that ended already. Nothing once the publisher is dropped.
    ///
    /// [`ITopic::unsubscribed`]: crate::aidl::ITopic::ITopic::unsubscribed
    pub fn unsubscribed(&self) {
        if let Some(topic) = self.topic.upgrade() {
            topic.unsubscribed();
        }
    }

    /// Answer [`ITopic::status`]: the topic and each subscription it holds after taking out
    /// those that ended, as [`Publisher::stats`] reads them, for a caller the topic's
    /// [`inspect`](crate::PublisherBuilder::inspect) admits; `EX_SECURITY` for another.
    /// [`ITopic::ERROR_CLOSED`] once the publisher is dropped. A closed publisher still answers.
    ///
    /// Call it from the handler of the call, on the thread the call arrived on: the caller it
    /// checks is that call's, and on any other thread it is this process, which the default
    /// rule admits. For an admitted caller it takes the topic's lock, which a publish on
    /// a [`lossless`](crate::PublisherBuilder::lossless) topic holds while it waits for room, so
    /// the answer can wait up to that timeout; a refused caller is answered without it.
    ///
    /// [`ITopic::status`]: crate::aidl::ITopic::ITopic::status
    /// [`ITopic::ERROR_CLOSED`]: crate::aidl::ITopic::ERROR_CLOSED
    pub fn status(&self) -> BinderResult<TopicStatus> {
        let topic = self.topic.upgrade();
        let topic = topic.ok_or_else(|| refuse(ERROR_CLOSED, "the publisher has been dropped"))?;
        topic.inspected()?;
        Ok(topic.status())
    }

    /// Answer a binder dump (`dumpsys` on Android) without writing on the binder thread:
    /// [`status`](Self::status)'s reply as text, one line for the topic and one per
    /// subscription. A caller the topic's [`inspect`](crate::PublisherBuilder::inspect) refuses
    /// is told so in the text, and a publisher dropped writes that it is. `args` are not read.
    ///
    /// An `ITopic` of the application's own calls it from its `rsbinder::Interface::dump_fd`,
    /// on the thread the call arrived on: the caller it checks is that call's. The status is
    /// read on that thread under the topic's lock, as [`status`](Self::status) reads it, waiting
    /// for it as that does. The text is written by the topic's [`rsbinder::DumpWriter`], on a
    /// thread of its own, so a caller that passes a pipe and does not read it holds that
    /// thread and no binder thread; the return is not the end of the dump.
    ///
    /// A topic writes one dump at a time, whichever of its acceptors is asked:
    /// `StatusCode::WouldBlock` while another is being written, without reading the status.
    /// What bounds the time a caller can hold the writer, and what does not, is
    /// [`rsbinder::DumpWriter`]'s.
    pub fn dump_fd(&self, fd: OwnedFd, _args: &[String]) -> rsbinder::Result<()> {
        self.dumps
            .send_with(fd, || Ok(self.dump_text().into_bytes()))
    }

    /// [`dump_fd`](Self::dump_fd)'s text, written to `writer` on the calling thread.
    ///
    /// The default `rsbinder::Interface::dump_fd` of an `ITopic` that overrides only `dump`
    /// ends here, on the binder thread, where `writer` is the caller's fd: a caller that does
    /// not read it holds that thread once the fd is full. Override `dump_fd` instead.
    pub fn dump(&self, writer: &mut dyn std::io::Write, _args: &[String]) -> rsbinder::Result<()> {
        writer
            .write_all(self.dump_text().as_bytes())
            .map_err(StatusCode::from)
    }

    /// The status as text, or why the caller of this thread's transaction gets none.
    fn dump_text(&self) -> String {
        match self.status() {
            Ok(status) => format!("{status}"),
            Err(refused) if refused.exception_code() == ExceptionCode::Security => {
                let caller = CallingContext::current();
                format!(
                    "rsbinder-topic: uid {} pid {} may not look at this topic\n",
                    caller.uid, caller.pid
                )
            }
            Err(_) => "rsbinder-topic: the publisher has been dropped\n".to_owned(),
        }
    }
}

impl fmt::Debug for Acceptor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Acceptor").finish_non_exhaustive()
    }
}

/// [`Shared`] without its payload type, which the acceptor does not have.
trait Accept: Send + Sync {
    /// [`take`](Self::take), and its event once the lock is let go.
    fn accept(self: Arc<Self>, request: &SubscribeRequest) -> BinderResult<TopicEndpoint> {
        #[cfg(feature = "tracing")]
        let payload = self.payload();
        let taken = self.take(request);
        #[cfg(feature = "tracing")]
        trace_taken(payload, &taken);
        taken
    }

    /// Refuse the subscription `request` asks for, or take it.
    fn take(self: Arc<Self>, request: &SubscribeRequest) -> BinderResult<TopicEndpoint>;

    /// The name of the payload type.
    #[cfg(feature = "tracing")]
    fn payload(&self) -> &'static str;

    /// Take out the subscriptions that ended.
    fn unsubscribed(&self);

    /// `EX_SECURITY` unless the caller may look at the topic.
    fn inspected(&self) -> BinderResult<()>;

    /// The topic and its subscriptions now.
    fn status(&self) -> TopicStatus;
}

impl<T: Payload + 'static> Accept for Shared<T> {
    fn unsubscribed(&self) {
        self.writer.unsubscribed();
    }

    fn inspected(&self) -> BinderResult<()> {
        let caller = CallingContext::current();
        let admitted = match &self.inspect {
            Some(inspect) => inspect.admits(&caller),
            None => {
                let own = rustix::process::getuid().as_raw();
                may_inspect(caller.uid, own, cfg!(target_os = "android"))
            }
        };
        if !admitted {
            return Err(Status::from((
                ExceptionCode::Security,
                "the publisher's `inspect` does not admit the caller",
            )));
        }
        Ok(())
    }

    fn status(&self) -> TopicStatus {
        let stats = self.writer.stats();
        let subscribers = stats.subscribers.iter().map(|info| SubscriberStatus {
            // The bits of the `u64`s and the `u32` uid, as the reply's other fields carry them.
            id: info.id as i64,
            uid: info.uid as i32,
            pid: info.pid,
            lagBytes: info.lag_bytes as i64,
            lost: info.lost as i64,
            waiting: info.waiting,
            evicted: info.evicted,
            unwaited: info.unwaited,
            pinned: info.pinned.map_or(-1, |slot| slot as i32),
        });
        TopicStatus {
            typeName: T::type_name().to_owned(),
            topicKind: self.kind.wire(),
            ringBytes: self.capacity as i64,
            lossless: self.lossless,
            published: stats.published as i64,
            bytes: stats.bytes as i64,
            evicted: stats.evicted as i64,
            subscribers: subscribers.collect(),
        }
    }

    #[cfg(feature = "tracing")]
    fn payload(&self) -> &'static str {
        T::type_name()
    }

    fn take(self: Arc<Self>, request: &SubscribeRequest) -> BinderResult<TopicEndpoint> {
        // Off the thread of the call there is no caller to read: this process would stand in.
        let known = asked_here(request) || rsbinder::calling_caller().is_some();
        if let Some(authorize) = &self.authorize {
            if !known {
                return Err(no_caller());
            }
            if !authorize.admits(&CallingContext::current()) {
                return Err(Status::from((
                    ExceptionCode::Security,
                    "the publisher's `authorize` does not admit the caller",
                )));
            }
        }
        if request.version != VERSION as i32 {
            return Err(refuse(
                ERROR_VERSION,
                "subscriber of another layout version",
            ));
        }
        // The empty name is a subscriber's that takes any type (`AnyType`).
        if !request.r#type.is_empty() && request.r#type != T::type_name() {
            return Err(StatusCode::BadType.into());
        }
        let pins = u32::try_from(request.pins)
            .ok()
            .filter(|&pins| pins <= MAX_PINS);
        let Some(pins) = pins.filter(|_| [WAKE_FUTEX, WAKE_FD].contains(&request.wake)) else {
            return Err(StatusCode::BadValue.into());
        };
        let token = request.token.as_ref().ok_or(StatusCode::UnexpectedNull)?;
        let control = request.control.as_ref().ok_or(StatusCode::UnexpectedNull)?;
        if !token.is_remote() && !asked_here(request) {
            return Err(StatusCode::BadValue.into());
        }
        // No call: a remote token is not asked for its interface (plan 16); outside the lock too.
        let subscription: Strong<dyn ISubscription> = token
            .clone()
            .into_interface()
            .map_err(|_| StatusCode::BadValue)?;
        // The subscriber's socket: sent on with per-call flags only, which it cannot change.
        let socket = match (request.wake, &request.wakeFd) {
            // A subscriber here could not sleep on the topic's read-only memory (`RO_WAIT`).
            (WAKE_FUTEX, None) if rsbinder::fmq::shm::RO_WAIT => None,
            (WAKE_FD, Some(socket)) if wake::is_stream_socket(socket.as_fd()) => {
                let socket = socket.as_fd().try_clone_to_owned();
                let socket = socket.map_err(StatusCode::from)?;
                wake::limit_send_buffer(&socket).map_err(StatusCode::from)?;
                Some(socket)
            }
            _ => return Err(StatusCode::BadValue.into()),
        };
        let control = ControlView::map(control.as_fd(), pins).map_err(status_of)?;
        let fd = self.fd.try_clone().map_err(StatusCode::from)?;
        let ring = layout::descriptor(fd, self.capacity).try_into()?;
        let pool = match &self.pool {
            Some(pool) => Some(Pool {
                memory: Some(ParcelFileDescriptor::new(
                    pool.fd.try_clone().map_err(StatusCode::from)?,
                )),
                // At most 4 GiB of pool, of 64-byte slots: both fit an `i32`.
                slots: pool.slots as i32,
                slotBytes: pool.slot_bytes as i32,
            }),
            None => None,
        };
        if !known {
            return Err(no_caller());
        }
        let caller = CallingContext::current();
        let uid = caller.uid;
        let list = Arc::downgrade(&self) as Weak<dyn Forget>;
        // The bits this publisher knows, and only those go back: the subscriber checks for its own.
        let flags = request.flags & FLAG_UNWAITED;
        let link = Link::new(
            control,
            (uid, caller.pid),
            socket,
            (token, subscription),
            list,
            flags & FLAG_UNWAITED != 0,
        )?;
        let link = Arc::new(link);

        let mut state = self.writer.lock();
        let gone = state.links.prune();
        let taken = if link.dead() {
            Err(StatusCode::DeadObject.into())
        } else if state.writer.ended() {
            Err(refuse(ERROR_CLOSED, "the publisher has been closed"))
        } else if state.links.len() >= self.max_subscribers
            || state.links.of_uid(uid) >= self.max_per_uid
        {
            Err(refuse(
                ERROR_FULL,
                "the publisher has no room for another subscription",
            ))
        } else {
            let start = state.writer.position();
            let id = state.links.push(link.clone(), start);
            Ok((start, state.writer.next_index(), id))
        };
        // Unmapped and unlinked after the lock: `link` too, when it was refused.
        self.writer.unlock(state, gone);
        drop(link);
        let (start, index, id) = taken?;
        Ok(TopicEndpoint {
            version: VERSION as i32,
            ring,
            headerOffset: HEADER_OFFSET as i32,
            // The bits of the `u64` position and `u32` index; the subscriber reads them back so.
            start: start as i64,
            startIndex: index as i32,
            pool,
            topicKind: self.kind.wire(),
            id: id as i64,
            flags,
            typeName: T::type_name().to_owned(),
        })
    }
}

impl<T: Payload> Forget for Shared<T> {
    fn forget(&self, dead: &Arc<Dead>) {
        let mut state = self.writer.lock();
        let gone = state.links.remove(dead);
        self.writer.unlock(state, gone.into_iter().collect());
    }
}

/// The refusal of a subscription call made where its caller cannot be read.
fn no_caller() -> Status {
    Status::from((
        ExceptionCode::Security,
        "the subscription call is not one this thread handles or makes",
    ))
}

/// The event of a subscription call to a topic of `payload`, taken or refused.
#[cfg(feature = "tracing")]
fn trace_taken(payload: &str, taken: &BinderResult<TopicEndpoint>) {
    let caller = CallingContext::current();
    let (uid, pid) = (caller.uid, caller.pid);
    match taken {
        Ok(endpoint) => {
            let id = endpoint.id as u64;
            let unwaited = endpoint.flags & FLAG_UNWAITED != 0;
            event!(debug, payload, id, uid, pid, unwaited, "subscription taken");
        }
        Err(status) => event!(debug, payload, uid, pid, reason = %status, "subscription refused"),
    }
}

/// The binder [`Publisher::as_binder`] returns.
struct Service {
    acceptor: Acceptor,
}

impl Interface for Service {
    fn dump_fd(&self, fd: OwnedFd, args: &[String]) -> rsbinder::Result<()> {
        self.acceptor.dump_fd(fd, args)
    }
}

impl ITopic for Service {
    fn r#status(&self) -> BinderResult<TopicStatus> {
        self.acceptor.status()
    }

    fn r#subscribe(&self, request: &SubscribeRequest) -> BinderResult<TopicEndpoint> {
        self.acceptor.accept(request)
    }

    fn r#unsubscribed(&self) -> BinderResult<()> {
        self.acceptor.unsubscribed();
        Ok(())
    }
}
