// Copyright 2026 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Helpers for a process that sits between two others.
//!
//! A **gateway** re-publishes a service it reached over one transport onto
//! another (see the book's [cross-transport chapter]). Plain data flows
//! through it untouched, but every *binder object* crossing it has to be
//! unwrapped and wrapped again: a proxy of one session cannot enter a parcel
//! of another, and rsbinder refuses it at write time.
//!
//! A gateway that changes nothing is one call: `BnFoo::new_binder(proxy)`.
//! A gateway that has to change some methods — the ones carrying a binder,
//! say — implements the generated `IFooDelegate` trait, whose every method
//! forwards to the upstream by default, overrides just those, and publishes
//! the pair as a [`Delegating`](crate::bridge::Delegating)
//! (`BnFoo::new_binder(Delegating::new(proxy, hooks))`).
//!
//! Wrapping a binder argument is one call too — `BnCallback::new_binder(cb)`.
//! Doing it *per forwarded call* is the trap: each `new_binder` mints a new
//! object, so the upstream sees a different callback identity every time and
//! any interface that pairs registration with removal by identity breaks.
//! [`Rewrap`](crate::bridge::Rewrap) is the memo table that fixes it — same
//! remote in, same local out.
//!
//! [cross-transport chapter]: https://hiking90.github.io/rsbinder/cross-transport-services.html

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::binder::{DeathRecipient, FromIBinder, Interface, SIBinder, Strong, WIBinder};

/// An upstream handle plus the hooks that override some of its methods: the
/// service a gateway publishes when it changes only part of an interface.
///
/// For every AIDL interface `IFoo` the generator emits a trait
/// `IFooDelegate` and `impl<H: IFooDelegate> IFoo for Delegating<dyn IFoo, H>`.
/// Each `IFooDelegate` method takes the upstream as its first argument and
/// by default forwards the call to it unchanged, so a gateway overrides only
/// the methods it has to change and publishes the result with the usual
/// constructor:
///
/// ```ignore
/// use rsbinder::bridge::{Delegating, Rewrap};
///
/// struct Hooks {
///     callbacks: Rewrap<dyn ICallback>,   // Rewrap::new(BnCallback::new_binder)
/// }
///
/// impl IFooDelegate for Hooks {
///     // The one method with a binder argument; every other method forwards.
///     fn register(
///         &self,
///         upstream: &Strong<dyn IFoo>,
///         cb: &Strong<dyn ICallback>,
///     ) -> BinderResult<()> {
///         upstream.register(&self.callbacks.wrap(cb))
///     }
/// }
///
/// let service = BnFoo::new_binder(Delegating::new(upstream, Hooks { callbacks }));
/// ```
///
/// # What the defaults do and do not do
///
/// - A forwarded call passes its arguments through as they are. Plain data
///   needs nothing more. A binder argument does when it crosses stacks: a
///   proxy of one session written into a parcel of another (an RPC caller's
///   callback forwarded to a kernel upstream, or two RPC sessions) is refused
///   with `InvalidOperation`, so such a gateway overrides that method and
///   re-wraps the binder ([`Rewrap`]). Nothing forces the override, because a
///   delegate whose caller and upstream share one stack (both on kernel
///   binder) forwards a binder correctly as it is. The generator does not
///   re-wrap on its own (plan 2-22 D-3): only the gateway knows whether a
///   binder's identity matters to the upstream.
/// - `getInterfaceVersion` / `getInterfaceHash` (on a versioned interface)
///   forward too, so the gateway reports the upstream's values. The generated
///   dispatch then answers a caller with at most the gateway module's own
///   `VERSION` (and its own `HASH` in that case), since the gateway cannot
///   dispatch a method its module does not have (plan 17 D-16).
/// - The delegate is sync only (plan 2-22 D-2). A sync `Bn*` is reachable
///   from async clients as any sync service is.
/// - [`Interface`] on `Delegating` forwards `as_binder`, `dump` and
///   `dump_fd` to the upstream, as `Strong`'s own impl does: the hooks are not
///   asked.
///
/// `I` is always a `dyn IFoo` in practice; it is a parameter so that one
/// library type serves every generated interface.
pub struct Delegating<I: FromIBinder + ?Sized, H> {
    upstream: Strong<I>,
    hooks: H,
}

impl<I: FromIBinder + ?Sized, H> Delegating<I, H> {
    /// Pair `upstream` with the `hooks` that override some of its methods.
    pub fn new(upstream: Strong<I>, hooks: H) -> Self {
        Self { upstream, hooks }
    }

    /// The handle the default methods forward to.
    pub fn upstream(&self) -> &Strong<I> {
        &self.upstream
    }

    /// The hooks given to [`new`](Self::new).
    pub fn hooks(&self) -> &H {
        &self.hooks
    }

    /// The upstream handle and the hooks, taken apart again.
    pub fn into_parts(self) -> (Strong<I>, H) {
        (self.upstream, self.hooks)
    }
}

impl<I: FromIBinder + ?Sized, H: Send + Sync> Interface for Delegating<I, H> {
    fn as_binder(&self) -> SIBinder {
        self.upstream.as_binder()
    }

    fn dump(&self, writer: &mut dyn std::io::Write, args: &[String]) -> crate::Result<()> {
        self.upstream.dump(writer, args)
    }

    fn dump_fd(&self, fd: std::os::fd::OwnedFd, args: &[String]) -> crate::Result<()> {
        self.upstream.dump_fd(fd, args)
    }

    fn shell_command(&self, cmd: &crate::shell::ShellCommand) -> crate::Result<i32> {
        self.upstream.shell_command(cmd)
    }
}

impl<I: FromIBinder + std::fmt::Debug + ?Sized, H: std::fmt::Debug> std::fmt::Debug
    for Delegating<I, H>
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Delegating")
            .field("upstream", &self.upstream)
            .field("hooks", &self.hooks)
            .finish()
    }
}

/// One remote → one local wrapper, for as long as the pair is alive.
///
/// # Why it exists
///
/// A gateway forwarding `register(cb)` must hand its upstream a binder of
/// its own, not the caller's proxy. Written inline that is
/// `BnCallback::new_binder(cb.clone())`, which is correct per call and wrong
/// across calls: `register(cb)` then `unregister(cb)` arrive upstream as two
/// unrelated objects, so the removal matches nothing.
///
/// `Rewrap` keeps the mapping, so the second call re-uses the wrapper the
/// first one made. In a gateway built on [`Delegating`], the two hooks that
/// carry the callback are the only methods it overrides:
///
/// ```ignore
/// struct Hooks {
///     callbacks: Rewrap<dyn ICallback>,
/// }
///
/// impl IFooDelegate for Hooks {
///     fn register(&self, up: &Strong<dyn IFoo>, cb: &Strong<dyn ICallback>) -> BinderResult<()> {
///         up.register(&self.callbacks.wrap(cb))
///     }
///     fn unregister(&self, up: &Strong<dyn IFoo>, cb: &Strong<dyn ICallback>)
///         -> BinderResult<()>
///     {
///         up.unregister(&self.callbacks.wrap(cb))   // same object
///     }
/// }
///
/// let hooks = Hooks { callbacks: Rewrap::new(BnCallback::new_binder) };
/// let service = BnFoo::new_binder(Delegating::new(upstream, hooks));
/// ```
///
/// # Lifetimes
///
/// The table holds **weak** references to both halves, so it never keeps a
/// wrapper alive on its own: the wrapper lives exactly as long as the
/// upstream holds it. Once the upstream drops it — or the remote dies, or
/// its session ends — the entry stops matching and the next `wrap` mints a
/// fresh object, which is the correct answer at that point.
///
/// Dead entries are also removed eagerly, by a death notification on the
/// remote, and swept whenever the table is next written to; [`purge_dead`]
/// forces a sweep.
///
/// Identity is the remote's `Arc` address. A live entry holds its own weak
/// reference to that allocation, so the address cannot be recycled while the
/// entry stands; a hit is still confirmed against the stored binder.
///
/// `Rewrap` is transport-agnostic: the remote may be an RPC proxy or a
/// kernel one.
///
/// # Implementation notes
///
/// - `wrap` mints outside the table lock: `make_local` is user code,
///   `link_to_death` reaches the driver or the RPC session, and a re-entrant
///   `wrap` from inside `make_local` would deadlock on the non-reentrant
///   `std::sync::Mutex`. Unlinks likewise run after the lock is dropped.
/// - The death link is best effort: a local binder has no death to report
///   (`InvalidOperation`), and a proxy whose peer is already gone returns
///   `DeadObject`. Either way a later sweep (the next `wrap` miss, or
///   `purge_dead`) collects the entry once either half is gone; a call's own
///   sweep runs before its entry is inserted.
/// - When two threads race to the same remote, the wrapper already in the
///   table wins, since it may already be upstream — unless it fails to cast
///   to `I`, in which case the new one displaces it and the displaced entry
///   is unlinked with the swept ones.
/// - The table is swept on the `wrap` miss path only: minting a binder and a
///   death link costs far more than scanning the table, and the sweep bounds
///   the table without a timer.
/// - The death callback evicts an entry only if its remote is the binder that
///   died, since the key may have been re-used. Liveness cannot stand in for
///   identity: both obituary drivers hold a strong reference to the remote
///   across the callback. The callback does not unlink; the link dies with
///   the reporting proxy.
/// - Dropping the table unlinks every entry. Otherwise each proxy keeps a
///   dead `Weak` in its recipient list, which on the kernel arm blocks every
///   later `BC_REQUEST`/`BC_CLEAR` transition.
/// - An entry leaves the table outside `Drop` and the death callback only
///   through `take_removed`, which returns every swept entry and whatever an
///   insert displaced. Dropping an entry in place only makes it inert (a
///   proxy's recipient list never shrinks on its own), so the caller unlinks
///   each returned entry once it has dropped the table lock, since unlinking
///   reaches into the proxy.
/// - `unlink_all` finishes the list even when one entry's unlink panics.
///   Nothing prunes a dead `Weak` from a proxy's recipient list, and
///   `link_to_death` queues `BC_REQUEST_DEATH_NOTIFICATION` only while that
///   list is empty, so one skipped unlink costs an unrelated later caller its
///   death notification on that proxy. A kernel unlink that clears the
///   registration panics on a poisoned death registry lock, which a panic
///   under that lock leaves behind, so once one such unlink panics every
///   later one panics too. The first panic is re-raised once the list is finished, so a
///   non-`Drop` caller still fails; `Drop` swallows it, since unwinding out of
///   a drop during another unwind aborts.
/// - There is no `Default`: the only argument-free factory is `|p| p`, which
///   hands the remote straight back and is then refused at the transport
///   boundary — a silently wrong table is worse than none.
///
/// [`purge_dead`]: Self::purge_dead
#[must_use = "dropping the table unlinks the death links of every wrapper it made"]
pub struct Rewrap<I: FromIBinder + ?Sized> {
    // `Box<dyn Fn>`, not a fn pointer, so a capturing closure is accepted too.
    make_local: Box<dyn Fn(Strong<I>) -> Strong<I> + Send + Sync>,
    // `Arc` so a `Reaper` can hold a `Weak` to just the map: free of `I`, out of any cycle.
    entries: Arc<Mutex<HashMap<usize, Entry>>>,
}

struct Entry {
    remote: WIBinder,
    local: WIBinder,
    /// Owned here: the death link holds only a `Weak` to its recipient.
    reaper: Arc<Reaper>,
}

impl Entry {
    /// The live `(remote, local)` pair, or `None` if either half is gone.
    fn live(&self) -> Option<(SIBinder, SIBinder)> {
        Some((self.remote.upgrade().ok()?, self.local.upgrade().ok()?))
    }

    /// Undo the death link (dropping only makes the entry inert); call without the table lock.
    fn unlink(&self) {
        if let Ok(remote) = self.remote.upgrade() {
            let _ = remote.unlink_to_death_arc(&self.reaper);
        }
    }
}

/// Sweep dead entries and do `insert`; returns swept + displaced ones to unlink after unlocking.
fn take_removed(entries: &mut HashMap<usize, Entry>, insert: Option<(usize, Entry)>) -> Vec<Entry> {
    let keys: Vec<usize> = entries
        .iter()
        .filter(|(_, e)| e.live().is_none())
        .map(|(k, _)| *k)
        .collect();
    let mut removed: Vec<Entry> = keys.iter().filter_map(|k| entries.remove(k)).collect();
    if let Some((key, entry)) = insert {
        // A still-live entry under `key` is displaced and returned like a swept one.
        removed.extend(entries.insert(key, entry));
    }
    removed
}

/// Unlink every entry, past a panicking one; `resume` re-raises the first. See `Rewrap` impl notes.
fn unlink_all(dead: &[Entry], resume: bool) {
    let mut first: Option<Box<dyn std::any::Any + Send>> = None;
    for e in dead {
        if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| e.unlink()))
        {
            log::error!(
                "Rewrap: unlink panicked ({}); a death link is left registered on the remote",
                crate::error::panic_message(&payload)
            );
            if first.is_none() {
                first = Some(payload);
            }
        }
    }
    if let Some(payload) = first {
        if resume {
            std::panic::resume_unwind(payload);
        }
    }
}

/// Removes one entry when its remote dies; the `Weak` table keeps a death link from pinning it.
struct Reaper {
    table: std::sync::Weak<Mutex<HashMap<usize, Entry>>>,
    key: usize,
}

impl DeathRecipient for Reaper {
    fn binder_died(&self, who: &WIBinder) {
        let Some(entries) = self.table.upgrade() else {
            return;
        };
        let mut entries = entries.lock().expect("rewrap table poisoned");
        // Match identity, not liveness (key may be re-used); see `Rewrap` implementation notes.
        if entries.get(&self.key).is_some_and(|e| e.remote == *who) {
            entries.remove(&self.key);
        }
        // No unlink: the link dies with the proxy that is reporting it.
    }
}

impl<I: FromIBinder + ?Sized> Rewrap<I> {
    /// Build a table whose wrappers are made by `make_local`.
    ///
    /// `make_local` is normally `BnCallback::new_binder` itself: the generated
    /// `impl ICallback for Strong<dyn ICallback>` forwards every method, so the
    /// remote satisfies `new_binder`'s bound. A callback interface whose own
    /// methods need changing on the way passes
    /// `|cb| BnCallback::new_binder(Delegating::new(cb, CallbackHooks))` instead.
    pub fn new(make_local: impl Fn(Strong<I>) -> Strong<I> + Send + Sync + 'static) -> Self {
        Self {
            make_local: Box::new(make_local),
            entries: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// The local wrapper for `remote`, minting one on first sight.
    ///
    /// Calling this twice with the same live remote returns the *same*
    /// object, which is the point. It is infallible: anything that would
    /// make the cached answer wrong (a dead remote, a dropped wrapper, an
    /// interface cast that no longer holds) falls back to a fresh wrapper.
    pub fn wrap(&self, remote: &Strong<I>) -> Strong<I> {
        let remote_binder = remote.as_binder();
        let key = key_of(&remote_binder);

        if let Some(hit) = self.lookup(key, &remote_binder) {
            return hit;
        }

        // Mint outside the lock (user code, driver calls); see `Rewrap` implementation notes.
        let local = (self.make_local)(remote.clone());
        let reaper = Arc::new(Reaper {
            table: Arc::downgrade(&self.entries),
            key,
        });
        // Best effort: a later sweep collects a failed link; see `Rewrap` implementation notes.
        let _ = remote_binder.link_to_death_arc(&reaper);

        let mut entries = self.entries.lock().expect("rewrap table poisoned");
        // A racing thread's wrapper may already be upstream, so it wins if it casts to `I`.
        if let Some((r, l)) = entries.get(&key).and_then(Entry::live) {
            if r == remote_binder {
                if let Ok(existing) = <I as FromIBinder>::try_from(l) {
                    drop(entries);
                    let _ = remote_binder.unlink_to_death_arc(&reaper);
                    return existing;
                }
            }
        }
        // Swept on the miss path only; this bounds the table without a timer.
        let dead = take_removed(
            &mut entries,
            Some((
                key,
                Entry {
                    remote: SIBinder::downgrade(&remote_binder),
                    local: SIBinder::downgrade(&local.as_binder()),
                    reaper,
                },
            )),
        );
        drop(entries);
        // Unlink outside the lock: it takes the proxy's recipient lock and can reach the driver.
        unlink_all(&dead, true);
        local
    }

    /// The remote that `local` wraps, if `local` is a wrapper this table
    /// made and both halves are still alive.
    ///
    /// This is the reverse of [`wrap`](Self::wrap), for an upstream that
    /// hands a wrapper back: it arrives as the gateway's own local object,
    /// and passing it to `wrap` would mint a wrapper of the wrapper instead
    /// of reaching the original remote. A gateway forwarding a returned
    /// binder downstream does
    ///
    /// ```ignore
    /// let cb = self.upstream.current_callback()?;
    /// let out = self.callbacks.remote_of(&cb).unwrap_or(cb);
    /// ```
    ///
    /// `None` for any binder the table did not make, a wrapper whose entry
    /// was swept, a remote that has died, and a remote that no longer casts
    /// to `I`. The lookup scans the table, so it costs one comparison per
    /// entry; the cast runs after the table lock is released, since it may
    /// query a proxy's descriptor.
    pub fn remote_of(&self, local: &Strong<I>) -> Option<Strong<I>> {
        let local = SIBinder::downgrade(&local.as_binder());
        let remote = {
            let entries = self.entries.lock().expect("rewrap table poisoned");
            entries
                .values()
                .find(|e| e.local == local)
                .and_then(|e| e.remote.upgrade().ok())?
        };
        <I as FromIBinder>::try_from(remote).ok()
    }

    /// Drop every entry whose remote or wrapper is gone, and report how many
    /// went. `wrap` sweeps too; this is for a gateway that wants to reclaim
    /// on its own schedule, and for tests.
    ///
    /// Not a pure table sweep: an entry collected because its *wrapper* is
    /// gone is also unlinked from its still-live remote, so a kernel proxy
    /// that loses its last recipient here emits `BC_CLEAR_DEATH_NOTIFICATION`
    /// and flushes it to the driver. An entry collected because the remote
    /// itself is gone costs nothing extra — there is no proxy left to unlink.
    pub fn purge_dead(&self) -> usize {
        let dead = {
            let mut entries = self.entries.lock().expect("rewrap table poisoned");
            take_removed(&mut entries, None)
        };
        unlink_all(&dead, true);
        dead.len()
    }

    /// How many pairs the table currently holds, dead ones included (see
    /// [`purge_dead`](Self::purge_dead)).
    pub fn len(&self) -> usize {
        self.entries.lock().expect("rewrap table poisoned").len()
    }

    /// Whether the table holds no pairs at all — dead ones included, like
    /// [`len`](Self::len).
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn lookup(&self, key: usize, remote_binder: &SIBinder) -> Option<Strong<I>> {
        let entries = self.entries.lock().expect("rewrap table poisoned");
        let (r, l) = entries.get(&key).and_then(Entry::live)?;
        // Confirm identity, in case the slot was re-keyed since the entry.
        (&r == remote_binder)
            .then(|| <I as FromIBinder>::try_from(l).ok())
            .flatten()
    }
}

impl<I: FromIBinder + ?Sized> Drop for Rewrap<I> {
    fn drop(&mut self) {
        // Unlink all, or each proxy keeps a dead `Weak`; see `Rewrap` implementation notes.
        let dead: Vec<Entry> = {
            // Never panic in a `Drop`: drain a poisoned table instead.
            let mut entries = self
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            entries.drain().map(|(_, e)| e).collect()
        };
        // `false`: a panic leaving `Drop` during an unwind would abort the process.
        unlink_all(&dead, false);
    }
}

// No `Default`: see `Rewrap` implementation notes.

impl<I: FromIBinder + ?Sized> std::fmt::Debug for Rewrap<I> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Rewrap").field("len", &self.len()).finish()
    }
}

// `Entry.remote`'s `Weak` keeps the allocation, so the address is not reused while keyed.
fn key_of(binder: &SIBinder) -> usize {
    binder.addr()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binder::{IBinder, Stability};
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// `unlink_to_death` counts or panics, like a proxy with a poisoned death registry lock.
    struct Unlinkable {
        panics: bool,
        unlinked: Arc<AtomicUsize>,
    }

    impl IBinder for Unlinkable {
        fn link_to_death(&self, _: std::sync::Weak<dyn DeathRecipient>) -> crate::Result<()> {
            Ok(())
        }
        fn unlink_to_death(&self, _: std::sync::Weak<dyn DeathRecipient>) -> crate::Result<()> {
            assert!(!self.panics, "injected unlink panic");
            self.unlinked.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn ping_binder(&self) -> crate::Result<()> {
            Ok(())
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
        fn as_transactable(&self) -> Option<&dyn crate::Transactable> {
            None
        }
        fn descriptor(&self) -> &str {
            "rsbinder.test.IUnlinkable"
        }
        fn is_remote(&self) -> bool {
            true
        }
        fn stability(&self) -> Stability {
            Stability::default()
        }
    }

    fn entry(panics: bool, unlinked: &Arc<AtomicUsize>) -> (SIBinder, Entry) {
        let b = SIBinder::new(Arc::new(Unlinkable {
            panics,
            unlinked: unlinked.clone(),
        }))
        .expect("SIBinder::new");
        let e = Entry {
            remote: SIBinder::downgrade(&b),
            local: SIBinder::downgrade(&b),
            reaper: Arc::new(Reaper {
                table: std::sync::Weak::new(),
                key: 0,
            }),
        };
        // The caller keeps `b` alive so `unlink`'s `remote.upgrade()` succeeds.
        (b, e)
    }

    /// One entry panicking must not cost the rest their unlink; `resume = true` re-raises it.
    #[test]
    #[serial_test::serial(panic_hook)]
    fn unlink_all_finishes_the_list_after_a_panic() {
        let unlinked = Arc::new(AtomicUsize::new(0));
        let (_k0, e0) = entry(false, &unlinked);
        let (_k1, e1) = entry(true, &unlinked); // panics
        let (_k2, e2) = entry(false, &unlinked);
        let dead = vec![e0, e1, e2];

        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let out =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unlink_all(&dead, true)));
        std::panic::set_hook(prev);

        assert!(out.is_err(), "resume=true must re-raise the entry's panic");
        assert_eq!(
            unlinked.load(Ordering::SeqCst),
            2,
            "the entries either side of the panicking one must still be unlinked"
        );
    }

    struct Callback;

    impl crate::Interface for Callback {}

    impl crate::hub::IServiceCallback for Callback {
        fn onRegistration(&self, _: &str, _: &SIBinder) -> crate::status::BinderResult<()> {
            Ok(())
        }
    }

    /// Plan 17 K-27: a wrapper maps back to its remote; a binder the table did not make, to none.
    #[test]
    fn remote_of_returns_the_remote_a_wrapper_was_made_for() {
        use crate::hub::{BnServiceCallback, IServiceCallback};

        let table: Rewrap<dyn IServiceCallback> = Rewrap::new(BnServiceCallback::new_binder);
        let remote = BnServiceCallback::new_binder(Callback);
        let other = BnServiceCallback::new_binder(Callback);
        let local = table.wrap(&remote);
        let other_local = table.wrap(&other);
        assert!(local.as_binder() != remote.as_binder());

        let back = table.remote_of(&local).expect("the wrapper's remote");
        assert!(back.as_binder() == remote.as_binder());
        let back = table
            .remote_of(&other_local)
            .expect("the other wrapper's remote");
        assert!(back.as_binder() == other.as_binder());

        assert!(
            table.remote_of(&remote).is_none(),
            "a remote is not a wrapper"
        );
        let unrelated = BnServiceCallback::new_binder(Callback);
        assert!(table.remote_of(&unrelated).is_none());
        // Wrapping the wrapper is what `remote_of` lets a gateway avoid: that wrapper is new.
        assert!(table.wrap(&local).as_binder() != local.as_binder());
    }

    /// `Drop` swallows the panic: unwinding out of a drop during another unwind aborts.
    #[test]
    #[serial_test::serial(panic_hook)]
    fn unlink_all_swallows_the_panic_for_drop() {
        let unlinked = Arc::new(AtomicUsize::new(0));
        let (_k0, e0) = entry(true, &unlinked); // panics first
        let (_k1, e1) = entry(false, &unlinked);
        let dead = vec![e0, e1];

        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let out =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unlink_all(&dead, false)));
        std::panic::set_hook(prev);

        assert!(out.is_ok(), "resume=false must not propagate");
        assert_eq!(unlinked.load(Ordering::SeqCst), 1);
    }
}
