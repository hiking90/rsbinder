# Migrating from 0.12 to 0.13

Every change in 0.13.0 that can break a program built against 0.12.0: a
compile error, a different value on the wire, or behavior a running program
can observe. Entries are grouped by area. Five of them change the bytes
between peers and say so: two under *Binder objects and process state*
(the stability word of a `Stability::Local` binder and of a relayed kernel
proxy) and three under *RPC transport*. An rsbinder peer of either release
accepts both the 0.12.0 bytes and the new ones, so none needs both ends
upgraded together; of the three, the oneway number's entry says what a peer
does with the 0.12.0 value. The CHANGELOG marks three more *RPC transport*
entries **wire**: the two about a held `DEC_STRONG` and the one about a parcel
that names other fds than it came with. Those change which connection a frame
leaves on, when it is written, or which parcel a peer accepts, and leave the
bytes of every frame as they were.

The additions and fixes themselves are listed in
[`CHANGELOG.md`](https://github.com/hiking90/rsbinder/blob/master/CHANGELOG.md);
a reference such as "(CHANGELOG *Fixed*)" points to the 0.13.0 section there.

## Typed casts and interface descriptors

- `Debug` of an `SIBinder`, `dyn IBinder` or `ProxyHandle` prints a
  descriptor it cannot learn without a transaction as `(not cached)`: a
  kernel or RPC proxy whose descriptor nothing has asked for yet (CHANGELOG
  *Changed*). 0.12.0 printed a kernel proxy's, which it always had, and an RPC
  proxy's first typed cast's descriptor, or an empty string before any.
- **A typed cast does not ask a proxy for its interface.**
  `SIBinder::into_interface`, `FromIBinder::try_from`, `Strong::try_from`
  and reading a `Strong<dyn I>` from a parcel convert a remote binder, kernel
  or RPC, of any interface, as AOSP C++ `interface_cast` and Java
  `asInterface` do; so do `Strong::clone`, `Weak::upgrade`, `into_sync` and
  `try_into_async`, which cast again. A remote object of another interface
  refuses the first two-way call: an AIDL-generated C++, NDK, Rust or
  rsbinder server answers `BadType`, a Java server `EX_SECURITY`
  (`Parcel.enforceInterface` throws `SecurityException`). A one-way call to
  it is dropped without an error. 0.12.0 compared a kernel proxy's
  descriptor, asked for when the binder was read, and returned `BadType`
  from the cast; an RPC proxy took the interface of its first typed cast,
  for every later reader of that address, and refused a cast to another
  with `BadType`. Code that cast to learn whether a binder implements an
  interface calls the new `SIBinder::into_interface_checked`. The service
  manager lookups (`hub::check_interface`, `try_get_interface`,
  `wait_for_interface`, their async forms), `connect`, `Client::get` and
  `try_get`, `RpcSession::get_interface`, `Reconnecting` and
  `rsbinder_topic::registry::RegistryResolver::new` cast with it and keep
  their `BadType`. Over RPC they now ask the remote, so a root or named
  service of another interface is refused where 0.12.0 accepted it and
  failed its calls: `connect` and `RpcSession::get_interface` return
  `BadType`, and `Reconnecting` treats it as a permanent error, so `build`
  fails or the helper closes, where 0.12.0 connected and each call returned
  `BadType`.
- `FromIBinder` has a required associated function,
  `interface_descriptor`, which `into_interface_checked` compares with the
  remote's answer. Generated code implements it; a hand-written `impl`
  returns its interface's descriptor.
- `Binder::<B>::try_from` of a remote binder returns `BadValue` (not a local
  binder) unless the proxy's descriptor is already known and differs, which
  is `BadType`. 0.12.0 returned `BadType` whenever the descriptor the proxy
  held differed: a kernel proxy's, asked for when it was read, or an RPC
  proxy's from its first typed cast, `""` before any, so an RPC proxy no
  typed cast had reached was `BadType` for every `B`.
- `cancel::cancel_remote` sends `cancel()` to a proxy, kernel or RPC, whose
  descriptor nothing has asked for; a binder of another interface drops
  that one-way call. A known other interface is still `BadType`. 0.12.0
  refused a kernel proxy of another interface, and an RPC proxy a typed
  cast had taken for another interface, with `BadType`. For the same
  binders, `BpMemoryHeap::map` and `BpMemory::resolve` get the server's
  refusal of the interface token (see the typed-cast item) rather than
  `BadType` from this process. A binder whose remote answered an empty
  descriptor is refused with `BadType` once that answer is known, where
  0.12.0 sent the call (shared memory over kernel or RPC; `cancel_remote`
  and streams over RPC).
- `descriptor()` of a kernel proxy (`IBinder::descriptor`,
  `ProxyHandle::descriptor`) and `ProxyHandle::prepare_transact(true)`, which
  writes it as the token, make a two-way `INTERFACE_TRANSACTION` when
  nothing has asked for the descriptor yet (CHANGELOG *Changed*). That call
  follows the calling thread's `CallRestriction`, so on a `FatalIfNotOneway`
  thread it panics. A query that fails makes `descriptor()` return `""` and
  `prepare_transact(true)` return the error, such as `DeadObject`. 0.12.0
  asked when the binder was read, with the restriction lifted for that
  call, and these functions read the stored answer: they neither panicked
  nor failed. Ask for the descriptor before setting `FatalIfNotOneway`, and
  call `try_descriptor()` where the error matters.
- `descriptor()` of an RPC proxy (`IBinder::descriptor`) and
  `RpcProxy::prepare_transact(true)` make a two-way `INTERFACE_TRANSACTION`
  when nothing has asked for the descriptor yet, as on kernel binder but
  without the `CallRestriction` (as in AOSP). Like any two-way RPC call it
  needs a connection to send on: when none becomes free within the session's
  timeout, or the session has no outgoing connection, it fails with
  `WouldBlock`: `descriptor()` returns `""` and logs it, and
  `try_descriptor()` and `prepare_transact(true)` return the error. A reply
  deadline that passes ends the session. 0.12.0 made no call: `descriptor()`
  returned the descriptor of the proxy's first typed cast or `""`, and
  `prepare_transact(true)` wrote that as the token.
- `__rpc_stamp_descriptor` is removed. It was `#[doc(hidden)]`, called by
  generated code from the same rsbinder; code that called it by hand to
  have `prepare_transact(true)` write a token drops the call, and
  `prepare_transact(true)` asks the remote for it.

## Service manager lookups

- **`hub::register_for_notifications`, `unregister_for_notifications`,
  `register_client_callback` and `try_unregister_service` return
  `BinderResult<()>`**, as `add_service` does, and so do the
  `ServiceManager` methods and the `hub::android_N` functions of those
  names. The service manager's exception reaches the caller: a refused name
  is `EX_SECURITY` rather than `StatusCode::FailedTransaction`. `?` into a
  `StatusCode` or `Box<dyn Error>` function still compiles; a `match` on a
  `StatusCode` becomes one on `exception_code()` or `transaction_error()`.
  On Android 10 all four return `EX_UNSUPPORTED_OPERATION`.
- **`hub::try_get_service` and `try_get_interface` return
  `BinderResult<Option<_>>`** (`Status`, not `StatusCode`), as every
  `hub::try_*` lookup does; `Err(StatusCode::X)` patterns become
  `Err(s) if s.transaction_error() == StatusCode::X`, and a denied lookup
  shows as `EX_SECURITY`. **`get_interface_async` is deprecated** in favour
  of `try_get_interface_async`, which is `Ok(None)` for a name that is not
  registered: `try_get_interface_async::<T>(name).await?.ok_or(StatusCode::NameNotFound)?`.
- The service manager lookups return the binder of a service whose process
  has died: `check_service` and `wait_for_service` return `Some`,
  `try_get_service` `Ok(Some)`, and the binder's first call returns
  `DeadObject`; `check_interface`, `wait_for_interface` and
  `try_get_interface` return `Err(DeadObject)` from the checked cast.
  0.12.0 failed reading the binder from the reply: `check_service` and
  `wait_for_service` returned `None`, `try_get_service` and
  `try_get_interface` the read's error (`Ok(None)` on Android 10), and
  `check_interface` and `wait_for_interface` `Err(NameNotFound)`.
- `hub::default` takes the context object (handle 0) as the service manager
  without asking for its descriptor, so a context manager that is not an
  `IServiceManager` is accepted and its calls fail as that object answers
  them. 0.12.0 returned `BadType` from `hub::default`.
- On Android 10, whose service manager sends no registration notice,
  `wait_for_service` and `wait_for_interface` wait in the loop the later
  versions use: after the first lookup misses, the next one comes a second
  later, not at once, and a service still missing logs "still waiting"
  every ten seconds. 0.12.0 looked again at once and logged one
  `register_for_notifications: not supported on Android 10` error per
  wait, but no "still waiting". The answer is the same; only a test that
  times the second lookup sees it.

## Binder objects and process state

- **`IBinder` no longer has `inc_strong`, `attempt_inc_strong`,
  `dec_strong`, `inc_weak` and `dec_weak`.** They counted nothing that
  decided a lifetime (the `Arc` does), and a stray `dec_strong(None)`
  panicked the next `SIBinder` drop in a debug build. Delete them from a
  hand-written `IBinder` impl; to release a binder, drop it
  (`service.dec_weak()?;` becomes `drop(service);`). `rpc_transact`, which
  skips `check_interface`, now takes an argument only rsbinder can build.
  `set_parceled` stays.
- **`ProcessState::init`, `init_with_mmap_size` and `init_default` return
  `Result<&'static ProcessState, StatusCode>`** instead of
  `Box<dyn Error>` (`?` into `Box<dyn Error>` still works). A second call
  with a different driver path, `max_threads` or mmap size returns
  `BadValue` instead of `Ok` with the earlier state (AOSP `initWithDriver`
  aborts); the same settings again stay `Ok`. `driver_name()` and
  `max_threads()` read the settings in force. A missing driver node is
  `NameNotFound`, a failed ioctl or mmap its errno status, a protocol
  version mismatch `NoInit`.
- **`rsbinder::thread_state` and `shared_memory::{heap, dealer, shared,
  wire}` are private modules**: `rsbinder::thread_state::X` becomes
  `rsbinder::X` (`rsbinder::CallingContext`, `rsbinder::get_calling_uid`),
  `rsbinder::shared_memory::heap::MemoryHeapBase` becomes
  `rsbinder::shared_memory::MemoryHeapBase`. The generated
  `cancel::android::os::…` and `permission_controller::android::os::…`
  modules are private too; their items stay at `rsbinder::cancel::*` and
  `rsbinder::permission_controller::*`. `__declare_binder_interface!` is
  `#[doc(hidden)]`.
- **`impl From<rustix::io::Errno> for StatusCode` is removed**, so `rustix`
  is in neither crate's public API. Convert an errno with
  `StatusCode::from(std::io::Error::from_raw_os_error(n))`; the mapping is
  unchanged.
- **`impl From<Stability> for i32` is removed.** Its value was the kernel
  wire word of the host the program ran on (the raw level, or android-12's
  `Category`, `(level << 24) | 1`, on an Android SDK 31/32 device), which
  is not the word an RPC session writes. A parcel writes a binder's
  stability word itself, in its wire's form, when it writes the binder
  (`parcel.write(&binder)`). Compare levels with `Stability::includes` or
  `==`; `Stability::try_from(i32)` still decodes either form read from a
  parcel. Code that needs AOSP's raw `Stability::Level` matches the
  variant: `Local` 0, `Vendor` `0b000011`, `System` `0b001100`, `Vintf`
  `0b111111`.
- **`ParcelableHolder::new(Stability)` is deprecated; use
  `ParcelableHolder::local()` or `vintf()`.** A holder's wire stability is
  LOCAL or VINTF only: `new(Stability::Vendor)` and `new(Stability::System)`
  now panic (they wrote LOCAL while behaving otherwise, and `Vendor` refused
  non-VINTF parcelables). Generated code uses `vintf()`.
- **A binder built with `Stability::Local` holds this process's level,
  `System`, and goes out with it** (CHANGELOG *Changed*); this changes the
  bytes on the wire. `Binder::new_with_stability(_, Stability::Local)` and
  the `stability:` argument of `declare_binder_interface!` resolve `Local`
  when the binder is built, as AOSP Rust's constructor does
  (`mark_local_stability`). `stability()` on it returns `System`, not
  `Local`, and the stability word after it is `System`'s: `0x0c`, or
  `0x0c000001` on an Android SDK 31/32 kernel and on the r34 RPC wire.
  0.12.0 wrote level 0 (`UNDECLARED`), which libbinder refuses on a
  non-null binder with `BAD_TYPE` on either wire, so such a binder never
  reached a libbinder peer; an rsbinder peer of either release accepts
  both. Over Android 10 kernel binder, whose parcel carries no stability
  word, the bytes stay the same and only `stability()` changes. Code that
  compares a native binder's `stability()` with
  `Stability::Local` compares with `System` instead. `Stability::Local`
  stays for a `ParcelableHolder` (`STABILITY_LOCAL`) and as the
  constructor argument.
- **A kernel proxy reports and sends back the first declared level it was
  received with, also when the proxy existed before that word was read**
  (CHANGELOG *Fixed*); this changes the bytes on the wire for such a
  binder. Reading a `ParcelableHolder` from a kernel parcel looks up the
  handles in its payload first, and so does
  `ProcessState::strong_proxy_for_handle`; 0.12.0 fixed those proxies at
  `System`, so a vendor or VINTF binder inside a holder reported `System`
  and was relayed with `System`'s word, which its libbinder owner refuses
  with `BAD_TYPE`. It now reports and is relayed with the level it arrived
  with. A kernel proxy that received `UNDECLARED` (0) reports `System`, not
  `Local`, and goes back with `System`'s word; on Android 10, which writes
  no stability word, every kernel proxy reports `System`, not `Local`. A
  later read of the same handle with another level keeps the first one
  and logs a warning once per handle, where libbinder refuses the parcel
  with `BAD_TYPE`. A proxy revived after its last strong reference dropped,
  while a `WIBinder` kept the handle, keeps the level the handle was
  received with.
- **`TransactionObserver`'s tag is `Option<Box<dyn Any>>`**, not
  `Option<Box<dyn Any + Send>>`: `on_transact` and `on_reply` run on the
  serving thread, so the tag may be a thread-bound guard; a
  `Box<dyn Any + Send>` still coerces. `TracingObserver` keeps the entered
  span as its tag.
- **`ServeOptions::threads` and `binder://?threads=` take effect on a
  running process**: `run` / `spawn` apply a ceiling that differs from the
  one in force through the new `ProcessState::set_max_threads`
  (`BINDER_SET_MAX_THREADS`, AOSP `setThreadPoolMaxThreadCount`), where
  0.12.0 returned `BadValue`. A started pool may grow but not shrink
  (`InvalidOperation`), and the two given with different values is
  `BadValue`. `ServeOptions::mmap_size` is still compared only, as a
  mapping cannot be resized.
- `RemoteProxy` has a required method, `prepare_request`. A type outside
  rsbinder that implements the trait must add it. Generated proxies reach
  the trait only through `as_remote`, which returns `ProxyHandle` and
  `RpcProxy` alone, so such a type was never driven by them.
- **The `Binder` constructors panic on a scheduler floor AOSP refuses.**
  `BinderFeatures::min_sched_policy` must be `SCHED_NORMAL` (0),
  `SCHED_FIFO` (1) or `SCHED_RR` (2), and `min_priority` within `-20..=19`
  for `SCHED_NORMAL` or `1..=99` for the two real-time policies; `None`
  stands for `SCHED_NORMAL` and `0`. AOSP `BBinder::setMinSchedulerPolicy`
  aborts on the same values. 0.12.0 masked the policy to two bits and the
  priority to one byte, so `SCHED_IDLE` (5) reached the driver as
  `SCHED_FIFO` and a priority of 300 as 44; `SCHED_BATCH`, which the
  0.12.0 documentation allowed, is now refused.
- **`ProcessState::start_thread_pool` leaves the pool unstarted when its
  first worker cannot be created**, so a later call tries again; 0.12.0
  marked the pool started and every later call did nothing. Opening a
  `binder://` `Client` and starting a kernel `Server` now return the
  failure as an `Err` (`try_start_thread_pool`, CHANGELOG *Added*) instead
  of succeeding with no pool.
- **A kernel proxy lookup (`hub` lookups, a parcel's binder read,
  `ProcessState::strong_proxy_for_handle`) fails on a flush only when the
  driver never took the proxy cache's `BC_INCREFS`**, and then with the
  driver's error on every thread. That command is taken back first, so no
  reference count is left behind. A flush that succeeds without the driver
  taking it (a pending `return_error` on the thread) fails the lookup with
  `InvalidOperation`. Any other failed flush, of a `BC_INCREFS` the driver
  took or of the proxy's `BC_ACQUIRE`, is logged and the lookup returns the
  proxy, whose drop sends the matching decrement, as AOSP
  `incStrongHandle` keeps a queued `BC_ACQUIRE`. 0.12.0 failed the lookup
  on a failed flush of either command: off a binder thread with the
  driver's error, and on a binder thread (one that joined the thread pool)
  with `DeadObject` for `BC_INCREFS`, the only one it flushed there; either
  way it left the command queued or applied with no decrement to match it.
  Where the flush succeeded without the driver taking `BC_INCREFS`, 0.12.0
  went on to the lookup's next transaction (a ping or the descriptor
  query), whose read takes the pending error first: the lookup failed with
  it (`FailedTransaction`, `DeadObject`), or returned the proxy when that
  error was the `BR_TRANSACTION_COMPLETE` a failed reply leaves or no
  transaction was sent (handle 0 on Android 10). A lookup made from a TLS
  destructor that runs after the binder thread state's own is
  `InvalidOperation`; 0.12.0 panicked there, which aborts the process.

## Calling identity and permissions

- **`CallingContext::default()` is gone; use `CallingContext::current()`.**
  `Default` read the caller at construction, so a `#[derive(Default)]`
  struct or an `unwrap_or_default()` recorded whichever caller happened to
  be current. `CallingContext` is `#[non_exhaustive]`.
- **`permission_controller::check_permission` decides kernel or RPC from
  `calling_caller()`, not from the parcel** (CHANGELOG *Security*). Its
  `reader` argument is no longer consulted. Inside an RPC transaction the
  check denies whatever parcel it is given; inside a kernel transaction it
  asks `PermissionManagerService` about that transaction's caller.
  Generated `@EnforcePermission` code is not affected: it passes the
  inbound parcel.
- **`clear_calling_identity()` outside a kernel transaction, and during an
  RPC dispatch, returns the token of this process's own uid and pid**, as
  AOSP does, instead of `0` (CHANGELOG *Security*). It still changes nothing
  there. Code that compared the token with `0` to tell whether it cleared
  anything compares `has_explicit_identity()` instead.

## Local binders and async

- **A sync-only local service converts to its async view.** `into_async`,
  `try_into_async` and the async `FromIBinder` cast of a binder published
  with `Bn*::new_binder` give the generated async proxy over the local
  binder, as AOSP's Rust backend does: each call is serialized into a
  parcel and runs the service's dispatch in this process. 0.12.0 refused
  the cast with `BadType` and `into_async` panicked. In a process without
  kernel binder (`ProcessState` not initialized) the cast is
  `InvalidOperation` and `into_async` panics saying so. A local binder of
  another `Remotable` that answers with the interface's descriptor gets
  the same in-process proxy, sync or async, where 0.12.0 refused it with
  `BadValue`. Off any transaction such a call has the new caller
  `Caller::InProcess { uid, pid }`, this process's own, and
  `@EnforcePermission` decides it for that identity; inside a handler it
  keeps the outer caller. The calling thread's strict-mode policy and work
  source are restored after the dispatch. `Strong::into_async` lists the
  four call semantics of one local object and what the in-process path
  does not do (no `DeadObject` mapping, no observer, `link_to_death` is
  `InvalidOperation`).
- **A generated async proxy runs its transact inline on a thread that is
  handling a transaction, whatever its `BinderAsyncPool`**, and
  `Tokio::spawn` always hands off to `spawn_blocking`. A pool written as
  the trait doc says keeps the kernel's deadlock avoidance and the RPC
  nested-call pin. Code that called `<Tokio as BinderAsyncPool>::spawn`
  directly inside a handler and relied on it running inline checks
  `is_handling_transaction()` itself.
- **In a handler, `wait_for_interface_async` runs inline.** Called while
  handling a transaction (`is_handling_transaction()`), the wait, the
  lookups it re-polls with and the interface check run on the handler's
  binder thread, as `try_get_interface_async` (0.12.0's
  `get_interface_async`), `check_interface_async`, `connect_async` and the
  generated async proxies already did, and as AOSP
  `binder_tokio::wait_for_interface` does. The first poll returns only when
  the service appears or the wait gives up, so `tokio::time::timeout`,
  `select!` and dropping the future do not end it there, and the handler's
  thread and its caller's reply stay held until then — for good, if the
  name is never registered. 0.12.0 ran the wait on the blocking pool, where
  a `timeout` around it fired while the runtime's timer advanced. For a
  bounded wait inside a handler, loop over `try_get_interface_async` under
  the `timeout`; each try is bounded and runs on the handler's thread:

  ```rust
  let svc = tokio::time::timeout(Duration::from_secs(5), async {
      loop {
          if let Some(svc) = rsbinder::try_get_interface_async::<dyn IFoo>(name).await? {
              break Ok::<_, rsbinder::Status>(svc);
          }
          tokio::time::sleep(Duration::from_millis(100)).await;
      }
  })
  .await;
  ```

  `check_interface_async` does not work in that loop: `checkService` never
  starts a lazy service, which registers only once something calls
  `getService` for it. The `sleep` needs a runtime whose timer advances
  (`TokioRuntime`'s *Stalls*). Outside a handler nothing changes.

## Parcel reads

Reads now follow AOSP Rust, the NDK and Java where 0.12.0 followed the
stricter C++ `Parcel`. No wire change: every writer still writes the same
bytes, so only a peer that wrote something unusual sees a difference.

- **Any nonzero presence word means present.** A nullable or structured
  parcelable, a `ParcelableHolder` and a default `Option<T>` treat only `0` as
  null. 0.12.0 refused every value but `0` and `1` with `UnexpectedNull`, so
  code that matched that error for a garbage word now reads the body.
  `ParcelFileDescriptor` still refuses a word other than `0` and `1`: AOSP
  reads it through C++ `Parcel::readData`, which does the same.
- **A malformed `String16` is null when null is allowed.** `Option<String>`
  returns `None`, and consumes what it read, for a negative length other than
  `-1`, a parcel too short for the length, or a missing NUL terminator;
  0.12.0 returned an error. `String` still fails, with `UnexpectedNull`
  whatever the cause. An unpaired surrogate is skipped instead of `BadValue`,
  and an interface token is compared by its raw units, so one holding such a
  surrogate is a mismatch. Check for `None` where a malformed string has to
  be told from a null one.
- **A `Status` message keeps the strict read,** as AOSP's
  `Status::readFromParcel` does: `-1` is no message, and anything else
  malformed fails the status with `UnexpectedNull`.
- **Array errors changed.** A length below `-1` is `BadValue`, not
  `UnexpectedNull`. A length past the bytes left is `NoMemory`, not
  `NotEnoughData`, and an array of non-scalar elements that runs out of bytes
  partway is `NotEnoughData`. A `char` array whose words run out stays
  `NotEnoughData`. A `sized_read` whose declared size ends past `i32::MAX` is
  `BadValue`.

## Code generation (`rsbinder-aidl`, macros)

- **`rsbinder` requires `rsbinder-aidl` with `=`.** Generated code calls
  hidden items of the `rsbinder` it was generated for, so another
  `rsbinder-aidl` patch in the same build no longer resolves. Interface
  code from an older generator keeps 0.12.0's `BadType` for the async cast
  of a sync-only local service.
- **A published service never reports a version above its generated
  module's `VERSION`.** The generated `on_transact` for
  `getInterfaceVersion` and `impl IFoo for Binder<BnFoo>` answer
  `min(service, VERSION)`, and `getInterfaceHash` answers the module's own
  `HASH` when the service's version was above it. A gateway built from an
  older `.aidl` than its upstream reported the upstream's version, whose
  newer methods its own `on_transact` cannot dispatch. The client-side
  `impl IFoo for Strong<dyn IFoo>` still reports the upstream's values.
- **A nested `.aidl` type named `{Interface}Delegate` is refused**: it
  collides with the generated delegate trait (CHANGELOG *Added*).
- **`declare_binder_interface!` is hidden from the docs**: it is for
  generated code; write interfaces with `#[rsbinder::interface]` or
  `.aidl`. Its `native` block takes `adapter:` and `r#async:` together or
  neither; one of them alone, or an async interface without them, is a
  `compile_error!` naming what is missing.
- **A constant expression whose `||` or `&&` the left operand decides is a
  diagnostic when the right operand is an unresolved name.**
  `const boolean X = true || TYPO;` and `false && TYPO` generated code in
  0.12.0, which never evaluated the right operand. AOSP's `aidl` evaluates
  both operands and rejects the name, so such a file never built for
  Android. Fix the name or add the missing `import`.

## RPC transport

- **The items deprecated in 0.12.0, and `Parcel::is_for_rpc` (deprecated in
  0.11.0), are removed**, as the 0.12.0 CHANGELOG announced. Each has a
  replacement 0.12.0 already had:

  | Removed | Use |
  |---|---|
  | `rpc::RpcUnixClientConfig::path(p, v)` / `abstract_name(n, v)` | `RpcClientConfig::unix(p, v)` / `unix_abstract(n, v)` |
  | `RpcSession::setup_unix_client_android13plus_with_config(cfg)` | `RpcSession::setup_client_android13plus_with_config(RpcClientConfig::unix(..))` |
  | `RpcSession::setup_unix_client_android13plus_fan_out(p, v, n)` | `setup_client_android13plus_with_config(RpcClientConfig::unix(p, v).outgoing_connections(n))` |
  | `RpcSession::setup_unix_client_android13plus_with_id(p, v, id)`, `ClientOptions::session_id` | set up a new session, then `add_outgoing_connection()` on it |
  | `RpcSession::connect_android13plus_fd_with_id(t, v, mode, id)` | `RpcSession::connect_android13plus_fd(t, v, mode)` |
  | `RpcSession::add_outgoing_connection_android13plus(..)` and `add_outgoing_connection_android13plus_with_config(cfg)` | `add_outgoing_connection()` on a session set up from an `RpcClientConfig` |
  | `RpcSession::add_incoming_connection_android13plus_with_config(cfg)` | `add_incoming_connection()` |
  | `RpcClientConfig::handshake_timeout(d)`, `ClientOptions::handshake_timeout` | `timeout`, which bounds each connect and handshake step too |
  | `rpc::EndReason::Unreadable`, `EndReason::Retired` | nothing: neither was produced; a serve loop reports `EndReason::SessionEnded` |
  | `Parcel::is_for_rpc()` | `!parcel.is_kernel_backed()` |

  A session id was already refused with `BadValue` by every setup call that
  took one, so only code that named these items stops compiling.

- **`RpcServer::run_background` returns `Result<RpcServerHandle>`, and
  dropping the handle stops the server.** The handle is `#[must_use]`; its
  drop, or `stop_and_join()` (which also returns how the accept loop
  ended), raises `stop_accepting`, joins the accept thread and calls
  `terminate`, which ends every session and joins its workers. 0.12.0
  returned a `JoinHandle<()>` whose drop detached the loop, and the server
  kept accepting after its last `Arc` went. `let bg =
  server.run_background();` becomes `let bg = server.run_background()?;`,
  and `server.stop_accepting(); bg.join()` becomes `bg.stop_and_join()?`.
  **`let _ = server.run_background();` still compiles without a warning
  and now stops the server on that line**: bind the handle to a named
  variable or keep it beside the server. A thread the OS refuses is an
  `Err` instead of a panic; `Server::spawn` returns it too, and
  `ServerGuard` wraps the handle.
- **A zero RPC deadline is refused with `BadValue`.**
  `RpcSession::set_reply_timeout` and `RpcServer::set_reply_timeout`,
  `set_idle_timeout` and `set_handshake_timeout` return `Result<()>` and
  refuse `Some(Duration::ZERO)`, keeping the value in force. A zero
  `RpcClientConfig::timeout` is
  refused by the setup call, a zero `ClientOptions::timeout` by
  `Client::open`, and a zero `ServeOptions` deadline by `Server::run` /
  `spawn`, all before connecting or registering a name. 0.12.0 read a zero
  reply or idle deadline as "no deadline" and a zero handshake deadline as
  "keep the 10 s default". `None` is still no deadline.
- **`RpcSession::set_timeout` is `set_reply_timeout`**, the name the server
  gives the same deadline; `set_timeout` is a deprecated alias, also
  returning `Result<()>`.
- **`RpcServer::set_max_threads` returns `Result<()>`.** It, `set_root` and
  `add_service` return `InvalidOperation` once `run` or `run_background`
  has started (AOSP `RpcServer` aborts there), and a server has either a
  `set_root` root or an `add_service` directory: whichever comes second is
  `InvalidOperation`. 0.12.0 let `add_service` replace a root silently and
  took changes that sessions already accepted never saw.
  `set_max_connections` still changes while the server runs.
- **`RpcClientConfig` has no lifetime parameter and owns its source**
  (`unix(impl AsRef<Path>, ..)`, `unix_abstract(impl AsRef<[u8]>, ..)`,
  `tls(impl Into<String>, port, impl Into<String>, ..)`), and the
  connector of `new(.., connect)` is `'static`. The session keeps it:
  **`RpcSession::add_outgoing_connection()` and
  `add_incoming_connection()`** open one more connection as the founding
  one was opened, with the session's own id, wire version and fd mode.
  `add_outgoing_connection_with_config`,
  `add_incoming_connection_with_config` and `RpcClientConfig::session_id`
  are deprecated. A session built from a transport (`connect_android13plus`,
  `from_preconnected_fd`, r34) has no connector, so the new calls return
  `InvalidOperation` there. On a server's session (`accept_android13plus`)
  `add_outgoing_connection_with_config` is `InvalidOperation` too, as
  `add_incoming_connection_with_config` already was: 0.12.0 connected and
  pooled that slot outside the server's `set_max_threads` cap. On an r34
  server's session (`RpcSession::new` with `AddressSpace::Acceptor`) the call
  is `InvalidOperation` as well, where 0.12.0 returned `BadType`. A server's
  outgoing slots are the callback slots its client opens with
  `add_incoming_connection()`.
- **`RpcSession::session_id()` and `serve_blocking_on` are no longer
  public.** The client-local id was never the one to echo; the server's is
  `get_session_id()`.
- **`RpcTransport::send_raw` and `recv_raw` are required; `send_frame` and
  `recv_frame` have default implementations** (a `u32` little-endian
  length and the body, through the raw calls). Every session moves its
  bytes through the raw calls, so a transport that implemented only the
  frame methods compiled in 0.12.0 and could open no session.
- **`RpcSession::new` and the bundled transport constructors
  (`UnixTransport`, `TcpDebugTransport`, `TlsTransport`, `VsockTransport`)
  return `rsbinder::Result`**, not `RpcResult`; a `.map_err(StatusCode::from)`
  after them can go, and a TLS handshake cut by its deadline is `TimedOut`.
  The `RpcTransport` methods keep `RpcResult`.
- **`RpcProxy::build_request` and `transact` are deprecated** in favour of
  the `RemoteProxy` methods they duplicated, `prepare_request` and
  `submit_transact`.
- **`rsbinder::rpc::{address, end, fd_mode, proxy, server, session}` are
  private modules**; everything public in them is reached through
  `rsbinder::rpc::*` (`rpc::session::RpcSession` becomes `rpc::RpcSession`).
  `RPC_SESSION_ID_NEW`, `SpecialTransaction`, `RpcAddress::unique` and
  `transport::insecure_warning_emitted` are gone from the API, and
  `RpcSession::accept_android13plus`, `accept_android13plus_fd`,
  `local_node_count` and `RpcServer::{live_session_node_count,
  session_live_conns, session_slot_count}` are `#[doc(hidden)]` behind the
  `test-util` feature.
- **A refused TLS certificate has its own status code** on Linux and
  Android: `StatusCode::Errno(-EKEYREJECTED)` (untrusted issuer, bad
  signature, wrong name, no certificate; the peer's `unknown_ca`,
  `access_denied`, `certificate_required` or `unsupported_certificate`
  alert), `-EKEYREVOKED` (revoked) or `-EKEYEXPIRED` (expired, not yet
  valid, an expired CRL; `certificate_expired`), where 0.12.0 returned
  `Unknown`, as AOSP still does. Other TLS failures stay `Unknown`. A rustls
  failure after the handshake is `RpcError::Io(InvalidData)` carrying the
  `rustls::Error`, as a handshake failure is, not `RpcError::Protocol`. An
  rsbinder TLS server half-closes and drains the client (at most 500 ms and
  64 KiB) after a failed handshake, so a TLS 1.3 client whose certificate
  was refused reads the alert instead of `DeadObject`. `Reconnecting::build`
  fails on a rejected or revoked certificate; the background thread keeps
  retrying it and reports it in `last_error()`; an expired one is never
  permanent.
- **With `rpc-tcp-debug`, an `IAccessor` connection that is an inet socket
  is refused with `BadType`** unless the process calls
  `rpc::set_accessor_plaintext_inet(true)`. The feature is unified across
  the build, so a debug feature enabled anywhere changed what a plain
  `get_service` accepted. `RpcSession::from_preconnected_fd` called
  directly is unaffected: its caller picked the socket.
- **A call from another thread on an RPC session whose every outgoing
  connection is held by a serve loop fails at once with `WouldBlock`.**
  That is a client session served with `serve_blocking` or `spawn_serve`
  and no fan-out connections. 0.12.0 waited for the slot under the session
  timeout, without end when none was set, although the loop gives the slot
  up only after a frame from the peer. A nested call from inside a handler
  still uses the serve loop's connection. A client that keeps calling opens
  incoming connections (`RpcClientConfig::incoming_connections`,
  `ClientOptions::incoming_connections`).
- **`link_to_death` on an RPC proxy of a session nothing reads is accepted on
  Linux and Android**, where 0.12.0 refused it with `InvalidOperation` as AOSP
  does. The first link starts a thread that watches the sockets of the outgoing
  connections until the session ends: it takes two descriptors and one per
  outgoing connection, and it delays the peer's sight of the close after the last
  handle drops by that thread's wake-up. Code that fell back to `spawn_serve` on the
  refusal no longer takes that path and goes on working. Off Linux and Android, and on
  a transport with no `peer_close_fd`, a live session's link is refused as before; a
  custom transport returns its socket from `peer_close_fd` to take part. A connection
  added after the thread started that has no socket, or whose socket cannot be
  duplicated, goes unwatched, with a log. `is_ended` turns
  `true` on such a session with no call. The recipient runs on the session's reaper
  thread, or, for a call the close failed with no reply to read, on that call's thread
  before it returns. If the watcher's thread or descriptors cannot be had,
  `link_to_death` returns what caused it in place of `InvalidOperation`, the recipient is not registered, and a
  later link can try again. A link on a session that has ended answers `DeadObject`, on
  every platform and transport; 0.12.0 refused it with `InvalidOperation` on a session
  with no incoming connection and no serve loop.
- **A serve loop's own write that fails ends it as `EndReason::Dispatch(status)`**, a
  lost stream. In 0.12.0 a `DEC_STRONG` that failed on the loop's connection ended the
  session and the next step read `EndReason::SessionEnded`; `into_result()` is
  `Err(DeadObject)` in both, so only code that matches on `reason` sees a change. A failure
  on another connection leaves the loop what the shutdown gives it, or `SessionEnded` if
  the session's end has taken its connection by its next step, and that order can decide
  between them; in 0.12.0 a failure on the loop's own thread was always `SessionEnded`. A
  write that finds the peer closed ends the loop with what the read reports, `EndOfStream`,
  `Ok(())` for a plain close, and the session is over by then: a frame the peer queued
  before it closed is not dispatched. 0.12.0's loop wrote nothing ahead of its read and
  dispatched such a frame. Another thread's release on the loop's connection between frames
  counts as such a write; if the session's end has taken the connection first there is no
  read, and it is `EndOfStream` even for a frame the peer cut. The receipt of a oneway is
  such a write on a loop in an outgoing
  connection, a client's `serve_blocking` or `spawn_serve`, at the android-13+ wire: a peer
  that sends oneways and closes leaves that loop `EndOfStream`, `Ok(())`, where 0.12.0 ended
  it as `SessionEnded`, `Err(DeadObject)`, and in both the oneways past the first whose
  receipt finds it closed do not run. A server's loop with no callback connection writes no
  receipt and runs them all, as in 0.12.0. A `TRANSACT` that a reply wait, or a loop of a
  session a fault ended, reads once the session is over runs no handler, where 0.12.0 ran it
  unless its node was already cleared. A reply wait's write of what its connection holds
  that fails returns that write's status, `TimedOut` for a send deadline.
- **`Receiver` and `Sink::open` over RPC ask for `TransportCaps::CALLBACKS`
  before anything else.** A client served only by `spawn_serve` and a live server
  session with no callback connection get `InvalidOperation` from `Receiver::new` in
  their own process; 0.12.0 opened the `Receiver` and the other end's `Sink::open`
  failed. A session that has ended gets `DeadObject` from both, as `Receiver::new` on a
  server session did in 0.12.0; 0.12.0's `Sink::open` returned `InvalidOperation` there.
  `Sink::open` asks before it checks its arguments, so `initial_credits` of 0 on such a
  session is the same value where 0.12.0 returned `BadValue`.
- **On an Android SDK 31/32 host the stability word after a binder on the
  android-13+ RPC wire changed** (CHANGELOG *Fixed*). It is the bare level
  (`0x0c` for a system binder), as on every other host; 0.12.0 wrote the
  android-12 `Category` (`0x0c000001`), the encoding that host's kernel
  binder uses. libbinder 13+ reads the word as an `int16_t` and refused
  every non-null binder of such a session (the root, arguments and replies)
  with `BAD_TYPE`; it now accepts a vendor, system or VINTF binder. An
  rsbinder peer of either release accepts both forms. Other hosts, the r34
  wire and kernel binder write the same bytes as 0.12.0.
- **An RPC proxy reports and sends back the stability level it arrived
  with**, as libbinder's `BpBinder` does (CHANGELOG *Fixed*).
  `SIBinder::stability()` and `IBinder::stability()` on the proxy, an
  android-16 accessor's root included, return that level: `Vintf` for a
  `@VintfStability` service, `Vendor` from a vendor libbinder peer; the
  first declared one (vendor, system or VINTF) if the proxy arrived more
  than once. The proxy goes back to its peer with the same level: the bare
  level on the android-13+ wire, the android-12 `Category` on r34. A proxy
  that has received only `UNDECLARED` (0), as a 0.12.0 rsbinder peer sends
  a `Stability::Local` binder, or levels naming no `Stability` reports and
  goes back as `System`. 0.12.0
  returned and wrote `System` for every RPC proxy, so code that filters
  proxies with `stability().includes(Stability::System)` now gets `false`
  for a `Vendor` one. libbinder refuses its own binder coming home with a
  level other than its own (`Stability::setRepr`), so handing a vendor or
  VINTF binder of a libbinder peer back to it, a callback or a token passed
  on in a later call, failed with `BAD_TYPE`. An rsbinder peer of either
  release does not check a non-null binder's level, so it accepts both.
  Kernel proxies follow the same rule now, except that a level naming no
  `Stability` is `BadValue` there (*Binder objects and process state*).
- **A session admits a further connection only from its founding
  connection's peer.** The rule is one check for every connection added to
  a session: an r34 join, an android-13+ attach (an incoming or a callback
  connection) and a client's own fan-out (`outgoing_connections`,
  `add_outgoing_connection()`, `add_incoming_connection()`). The peer must
  be the founding connection's: the same uid over a Unix socket, the same
  certificate fingerprint over mTLS, the same cid over vsock (a cid names a
  VM, not a process). An anonymous peer (plaintext TCP, or on the
  android-13+ wire a TLS server that asks no client certificate) joins an
  anonymous founder on the id alone, since there is nothing to compare: a
  peer that learns such a session's id can still join it. 0.12.0 compared the uid on an r34 join
  only: an android-13+ attach from another uid, and every vsock, TLS or TCP
  join or attach of the founder's transport kind, was admitted on the
  session id alone (CHANGELOG *Security*). A refused connection is closed
  and counted in `RpcServer::rejected_unknown_id_count` on the server, and
  is `BadType` on a client whose server answers from another peer. AOSP
  13+ checks only the 32-byte id; a libbinder or rsbinder client opens
  every connection of one session from one process with one TLS config, so
  it is not affected. A client whose fan-out reaches servers with different
  certificates (several backends behind one address) is refused the second
  connection; give each backend its own session.
- **An `RpcServer` set up with TLS (`setup_unix_server_tls`,
  `setup_tcp_server_tls`, `setup_vsock_server_tls`) refuses every r34
  join.** A connection whose r34 preamble names a session id is closed and
  counted in `rejected_unknown_id_count`; the founding connection serves as
  before. Android 12 libbinder has no TLS and an rsbinder r34 client opens
  one connection, so no client of either sends such a join.
- **An RPC server reads an interface token only before an AIDL call code**
  (`FIRST_CALL_TRANSACTION..=LAST_CALL_TRANSACTION`), as the kernel path
  and AOSP `RpcState` do: the generated stub checks the token, not the
  session. `EXTENSION_TRANSACTION`, `DEBUG_PID_TRANSACTION`,
  `DUMP_TRANSACTION` and a custom code outside that range reach the binder
  with the parcel at position 0. 0.12.0 read a token before every code but
  a two-way `PING` or `INTERFACE`, and failed a parcel without one with
  `NotEnoughData`; Android 17 libbinder's `getExtension` sends none. A
  handler of a non-call code whose client writes a token
  (`prepare_request`, `prepare_transact(true)`) now reads that token as
  payload: build the parcel with `prepare_transact(false)`. A oneway `PING`
  or `INTERFACE` succeeds where 0.12.0 logged an error.
- **`link_to_death` on an RPC proxy refuses a recipient with no strong
  reference left** with `BadValue`, as a kernel proxy always has: such a
  recipient could never be notified. 0.12.0 returned `Ok` and dropped it at
  the obituary. The checks run in the order `DeadObject` once the session has
  ended, then `InvalidOperation` (a session that neither reads nor can be watched)
  or what kept the watcher from starting, then `BadValue`. Keep a strong
  `Arc` of the recipient for as long as the link should last.
- An RPC session on the android-13+ wire takes a null binder's stability
  from the low 16 bits of the word, as libbinder 13+ does, and accepts a
  word such as `0x00010000`; 0.12.0 compared all 32 bits with `UNDECLARED`
  and refused it with `BAD_TYPE` (CHANGELOG *Fixed*). A null binder whose
  low 16 bits are not zero is still `BAD_TYPE`.
- **The frame API of the bundled socket transports follows their raw
  sends and reads.** `send_frame` on `UnixTransport`, `TcpDebugTransport`
  and `VsockTransport` is one `send_raw` of the length and the body, so a
  send deadline that expires before the first byte is `RpcError::Timeout`
  (the stream is still frame-synchronized) and one after it
  `Io(WouldBlock)`, each counted from the peer's last progress. 0.12.0
  reported `Io(WouldBlock)` at any position. Code that matched
  `Io(WouldBlock)` to detect a stalled `send_frame` also matches `Timeout`.
  `recv_frame` reads through `recv_raw`, so a peer that is still taking
  this end's bytes keeps its read deadline from expiring, as it already did
  for a session. `UnixTransport::send_frame_with_fds` waits for room in
  `poll` on Linux and Android instead of blocking in `sendmsg`; its deadline
  follows the same rule. Frames on the wire are unchanged.
- **Two transport errors carry another code.** Fds that arrive with no
  byte are `RpcError::Truncated` in the android-13+ reader too, where
  0.12.0 read them as a clean end (`EndOfStream`). A `sendmsg` with fds
  that takes nothing is `WriteZero` on Apple too, where 0.12.0 returned
  `EndOfStream`. Code that matched `EndOfStream` for these cases matches
  the new codes.
- **The last drop of an RPC proxy waits for no peer on any transport, and runs no
  death recipients on the dropping thread.** With no room in the socket a thread's own
  connection, in a reply wait as in a handler, holds the `DEC_STRONG` for its next frame
  or until the thread gives the connection back, and for a thread that drives no
  connection, or a oneway handler that wrote on a free outgoing connection, the
  session's reaper thread writes it once the peer reads, where 0.12.0's
  drop waited in the write. A transport that cannot send without waiting finds no room on
  every release, so a release there can come after the next reply: a custom
  `RpcTransport` without the hidden no-wait send, and TLS over a `TlsStream` with no
  `socket`. A connection its thread is about to read keeps no part of a frame, so on
  vsock, TLS over vsock included, and Apple platforms a handler's `drop`, and a `drop`
  in a reply wait, holds the
  release until the next frame there or the connection goes back. A handler that
  drops a proxy and then waits for what the peer does on that release waits for
  its own reply there, as it does on a full socket anywhere: wake it some other way.
  Where every outgoing connection is in a
  serve loop's read, the reaper waits for the peer's next frame, so a peer that sends
  nothing more keeps its node until the session ends. The frame's format and the
  amounts' sum are the same; the reaper's releases of one address can share a frame. A
  test that drops a proxy and then expects the peer's count to fall with the
  next reply keeps that order only while the socket has room; poll the count
  if it fills the socket first. A write that fails ends the session from the
  reaper thread, where 0.12.0 ended it in the drop: a recipient that expected
  to run before the drop returned, or on its thread, waits for the obituary.
- **A frame's fds refused for too many in flight for the uid** (`ETOOMANYREFS`)
  fail that call with `StatusCode::RpcError`, and a reply that had them fails the
  peer's call with `FAILED_TRANSACTION`. Both leave the session up, where 0.12.0
  ended the session on the transport error; the item after next is the one
  exception.
- **A frame whose fds a process could not take all of fails alone**, and the session
  stays up, where 0.12.0 and AOSP end the session. The causes are a full fd table,
  which clears when a descriptor is free, and a security module's refusal of an fd,
  which does not. From wire v1 no handler runs: a call whose reply lost fds gets
  `BadValue`, an incoming twoway replies `BadValue`, so its caller sees that status
  and this end only a log, and an incoming oneway is dropped with its sender told
  nothing. Code that counted on the session's end to learn of a lost oneway has to
  learn it another way. Below wire v1 (r34) a handler runs and a reply returns, and
  only a read of an fd that did not come is `BadValue`: a handler may have acted on
  what came before, and replies with success if it reads none of those lost. A frame
  past the limit of 64 fds ends the session when the process can take a whole frame's
  fds, and otherwise fails as above. A direct call of `RpcTransport::recv_raw_with_fds`
  or `recv_frame_with_fds` does not fail: it returns `Ok` with the fds that came, where
  0.12.0 returned `RpcError::Protocol`, so code that calls them compares that count
  with the one its frame names. This is measured on Linux and Android only.
- **A oneway refused before any byte (`FrameTooLarge`, `Protocol`) ends the session
  if another thread has already reserved the proxy's next async number**, where
  0.12.0 left a gap that held back later oneways to that address at the peer. The
  call still returns the refusal; `is_ended` tells the session went with it.
- **`RpcSession::new` and the session setups fail when the process cannot spawn the
  session's thread**, where 0.12.0 logged it and lost deferred `DEC_STRONG`s.
- **A oneway on an RPC proxy of an address received again before the last proxy's
  `DEC_STRONG` was written carries another number, and runs at the peer** (CHANGELOG
  *Fixed*). The frame's format is the same. The number goes on from the one the
  peer's node expects, where 0.12.0 restarted it at 0: the call returned `Ok`, an
  rsbinder peer dropped the oneway and a libbinder peer parked it. An rsbinder peer of
  either release runs the new number and still drops a 0.12.0 sender's. A handler that
  did not run in this case now runs; there is no code to change.
- **A `DEC_STRONG` a oneway handler holds leaves by another connection.** With no
  free connection it is handed to the reaper thread once the serve loop is back at
  its read, where 0.12.0 held it for the next reply on that connection. A test that
  reads the frame on the served connection reads it on the callback connection
  instead. A session with no callback connection still holds it.
- **Below wire v2 a proxy flattened into a parcel counts as a send**, as libbinder
  counts it. A dropped proxy's `DEC_STRONG` waits until the peer has paid each send,
  and a peer pays an argument only if it reads it. So a binder argument the peer never
  reads keeps the release, and the peer's node, until the session ends, where 0.12.0
  released it. A service that relies on the release should read its binder arguments,
  or use wire v2, where the peer enters them on receipt.
- **From wire v1 on, a parcel that names other fds than it came with is `BadValue`.** A
  handler does not run and a reply's call fails, where 0.12.0 ran the handler and failed
  only its read of a missing fd. A server with `set_receive_fds(false)` therefore
  refuses a call that sends an fd.
- **An object a parcel's table cannot back ends the session**, as libbinder ends it: a
  type this wire does not have, a binder in the table below v2, or a binder that fails
  to enter. The call fails with `BadValue`, or the status the binder's entry failed with,
  and `is_ended` is true, where 0.12.0 entered
  the rest of the parcel, failed the call and kept the connection.
- **A `DEC_STRONG` with no connection to go on is written later, not dropped.** A
  session with no outgoing connection writes it before a later reply or nested call on a
  connection the peer has called on, or on the peer's attach, where 0.12.0 dropped it and
  the peer's node stayed until the session ended. A test that reads the frames of a reply
  or nested call on such a session reads the `DEC_STRONG` first. A later proxy's oneway keeps the
  number the peer's node expects, where 0.12.0 could restart at 0 and the peer dropped
  or parked it.

## Streams and topics

- **`stream::Receiver::recv_timeout` returns `Result<T, RecvTimeoutError>`
  and `try_recv` returns `Result<T, TryRecvError>`**, the shape of
  `std::sync::mpsc`: `Err(Timeout)` / `Err(Empty)` while the stream runs,
  `Err(Ended)` on every call once it is over, and `Err(Failed(status))`
  once for a stream that ended in error (where `recv` yields
  `Some(Err(status))` once before `None`). 0.12.0 returned `Ok(None)` for
  both a timeout and an end, so a loop that called again on `Ok(None)`
  spun after the end. `recv`, `recv_async` and the `Iterator` are
  unchanged.
- **`stream::ReceiverPolicy` and `stream::SinkPolicy` are
  `#[non_exhaustive]`** with a `with_*` setter per field:
  `ReceiverPolicy { ring_use: x, ..Default::default() }` becomes
  `ReceiverPolicy::default().with_ring_use(x)`. `entry::WireProfile` is
  `#[non_exhaustive]`, and so is the `PeerIdentity::Local` variant: match
  `PeerIdentity::Local { uid, .. }`, build it with
  `PeerIdentity::local(uid, pid)`.
- `stream::Sink::open` asks no sink for its interface, so opening a stream
  in a binder handler never waits on the consumer. A sink whose interface
  is not known and is another one is accepted: its server refuses the
  one-way `onStart` and batches, and the producer waits for credit that does
  not come. 0.12.0 refused with `BadType` a kernel sink of another
  interface, having asked for its descriptor when the endpoint was read, and
  an RPC sink a typed cast had taken for another interface.
- A stream consumer accepts an `onStart` from a source whose interface
  nothing has asked for and is another one: that server drops the
  consumer's one-way `request` and `cancel`, and the consumer waits for
  batches that do not come. 0.12.0 ended the consumer's stream with
  `BadType` for a kernel source of another interface, having asked for its
  descriptor when the source was read, and for an RPC source a typed cast
  had taken for another interface.

## Fast Message Queue (`rsbinder-fmq`)

- **`MessageQueue::begin_write`, `begin_write_cached` and `begin_read`
  return a transaction, `WriteTxn` or `ReadTxn`; `commit_write`,
  `commit_write_cached` and `commit_read` are gone.** The transaction gives
  `write_at` (a `WriteTxn`) or `read_at` (a `ReadTxn`) and is committed with
  `commit()` (all of it) or `commit_first(n)` (a prefix):
  `if let Some(mut r) = q.begin_write(n)? { r.write_at(0, x)?; } q.commit_write(n)?;`
  becomes
  `if let Some(mut txn) = q.begin_write(n)? { txn.write_at(0, x)?; txn.commit()?; }`.
  A transaction dropped without a commit publishes or frees nothing (AOSP's
  Rust `WriteCompletion` commits the whole reservation on drop, which
  publishes elements never written). A commit cannot exceed its own
  reservation (`commit_first(n)` above `len` is `BadValue`), and one that
  finds this side's counter moved since its begin, or the peer's moved
  back, is `Corrupted`; 0.12.0 returned `BadValue("commit exceeds …")`
  there and accepted a commit with no begin.
- **`MessageQueue::write` and `read` return `Result<Transfer>`**
  (`Transfer::Done` / `Transfer::WouldBlock`, `is_done()`), not
  `Result<bool>`. `Transfer` is `#[must_use]`, so `q.write(&x)?;`, which
  loses the items of a write that would block, now warns.
- **`write_blocking` and `read_blocking` take the items and the timeout
  only**, waiting on and waking the default bits; other bits go through
  `write_blocking_with` / `read_blocking_with` and
  `Notify { wait, wake }`. `write_blocking(items, NOT_FULL, NOT_EMPTY, t)`
  becomes `write_blocking(items, t)`, `read_blocking(out, NOT_EMPTY,
  NOT_FULL, t)` becomes `read_blocking(out, t)`, and other masks become
  `*_with(.., Notify::new(wait, wake), t)` with `wait` a `NonZeroU32`.
  libfmq's `readBlocking` lists the wake mask before the wait mask, the
  reverse of the 0.12.0 positions; named fields cannot be swapped by
  position. `Some(Duration::ZERO)` tries once, never waits on the
  EventFlag word, and returns `TimedOut` when the transfer does not fit; a
  transfer that succeeds sets the wake bits, as with any timeout. 0.12.0
  waited on a deadline already past, which cleared the wait bits it found
  set.
- **`shm::futex_wait`, `shm::futex_wake`, `shm::RoWord32::wait` and `wake`
  take the bit mask as `NonZeroU32`**; the `BadValue("empty bit mask")`
  for `0` is gone. `EventFlag::wait(0)` is still `BadValue` and
  `EventFlag::wake(0)` a no-op, as in libfmq.
- **`AttachPolicy` is `#[non_exhaustive]`**: `AttachPolicy { max_capacity:
  n, require_seal: true, require_event_flag: e }` becomes
  `AttachPolicy::new(n).require_event_flag(e)`. `new` sets `require_seal`
  and leaves `require_event_flag` off; `.require_seal(false)` turns the
  seal check off. The fields stay readable.
- **A descriptor that `MessageQueue::attach` or `UnsyncReader::attach`
  refuses is `Error::InvalidDescriptor`, not `BadValue`**: flavor, quantum,
  grantor geometry and overlap, an fd that is unsealed, too small or a
  hugetlbfs file, a ring mapping over `isize::MAX` on 32-bit, and the
  `AttachPolicy` refusals. `BadValue` is for the caller's own arguments.
  `StatusCode::from` maps `InvalidDescriptor` to `BadValue`, so code that
  converts to a binder status sees no change.
- **`Error::Os` carries `rsbinder_fmq::Errno`, not `rustix::io::Errno`**, and
  `impl From<rustix::io::Errno> for rsbinder_fmq::Error` is removed, so a
  rustix major release is no longer a semver break of this crate.
  `Errno::raw()` gives the number and `Errno::from_raw` builds one;
  `std::io::Error::from` takes both `Errno` and `Error`.
- **`rsbinder_fmq::Error` has no `source()`.** 0.12.0's `Error::Os`
  returned its errno as the source while its `Display` was already the
  errno's message, so a reporter that walks the source chain (`anyhow`'s
  `{:#}`, `eyre`, `tracing`) printed it twice (CHANGELOG *Changed*). Code that took
  the errno through `err.source()` and a downcast now gets `None` without a
  build error; match `Error::Os(errno)` instead, or convert with
  `std::io::Error::from(err)` and read `raw_os_error()`.
- **`rsbinder_fmq::Regions::write_at` is no longer public**; write through
  `WriteTxn::write_at` / `UnsyncWriteTxn::write_at`. No transaction hands
  out a `&mut Regions`, so it could not be called.
- On a 32-bit target `MessageQueue::attach` refuses, with
  `InvalidDescriptor`, a data grantor whose `extent` plus `offset` modulo the page size is more than
  `isize::MAX` (2 GiB − 1). That sum is the length mapped for the ring, and
  `shm::Mapping` maps no more than a Rust slice may span. 0.12.0 passed the
  length to `mmap`: on 32-bit Linux it attached the queue when the address
  space had room for it (it does in an i686 process on an x86_64 kernel);
  on 32-bit Android bionic's `mmap64` refused the length with `ENOMEM`, so
  there only the error changes (`Os(ENOMEM)` to `InvalidDescriptor`). Only a
  descriptor with an `extent` within one page of `i32::MAX` and a data
  `offset` that is not a multiple of the page size can be refused; one from
  `MessageQueue::create` never is, and 64-bit targets are not affected. Make
  the ring smaller; on 32-bit Linux a data grantor on a page boundary
  attaches too.
- `MessageQueue::attach` refuses, with `InvalidDescriptor`, a descriptor in
  which a counter, the data or the EventFlag grantor names an fd that is a hugetlbfs
  file, such as a memfd created `MFD_HUGETLB`; the check is in
  `shm::Mapping::map`, which on Linux and Android calls `fstatfs`
  (`fstatfs64` on a 32-bit target) before each `mmap` and refuses an fd
  whose filesystem the kernel reports as hugetlbfs.
  0.12.0 mapped such a queue where the kernel allowed it and could not
  unmap it when the queue was dropped: the kernel rounds a hugetlbfs
  mapping up to the huge page size and refuses (`EINVAL`) the `munmap` of
  the length that was asked for, so the mappings stayed until the process
  ended. libfmq makes its queues with `ashmem_create_region` (ashmem, or an
  ordinary memfd), so a queue from libfmq or from `MessageQueue::create` is
  not refused. Back the queue with an ordinary memfd or with ashmem.
  No other fd is refused: where the `fstatfs` fails — SELinux denies
  `getattr` on the fd's filesystem, a seccomp filter answers the call with
  an error — the fd is mapped as in 0.12.0. The call is made by
  `MessageQueue::create` and `attach` too, so a seccomp filter that kills
  or traps on a system call outside its list must allow it; Android's
  filters do (bionic `SYSCALLS.TXT` lists `fstatfs64` and `fstatfs`).
- `MessageQueue::attach` refuses a descriptor of the unsynchronized flavor
  with `InvalidDescriptor("descriptor is not of the synchronized flavor")`
  (0.12.0: `BadValue("only the synchronized flavor is supported")`). The
  flavor now has types of its own (CHANGELOG *Added*).
- Off Linux and Android (macOS), `MessageQueue::create` and
  `MessageQueue::attach` return `Error::Unsupported` before they look at
  their arguments or make a system call. 0.12.0 checked `create`'s
  arguments first, so `create(0, ..)` was `BadValue`, and duplicated the
  descriptor's fds in `attach` first, so a failed duplication was `Os`.
  Neither release makes a queue on those targets.
- `Error::Unsupported` displays as "not supported on this target or kernel:
  it lacks memfd, futex, mmap, 64-bit atomics, a read-only 64-bit load or
  F_SEAL_FUTURE_WRITE" (0.12.0:
  "fast message queues need Linux or Android"). The functions of `shm`
  return the same error to callers that have no queue, and it is returned
  on Linux targets without 64-bit atomics as well. Code that compares the
  text needs the new one; matching on the variant is unaffected.
- **`MessageQueue::write`, `read`, `begin_write` and `begin_read` refuse
  more elements than the capacity with `BadValue`**, as the blocking calls
  and the unsync flavor already did; `begin_write_cached` refuses more than
  its `limit` (capped at the capacity) the same way. 0.12.0 returned
  `Ok(false)` / `Ok(None)`, the answer for "not now", and a loop that
  polled until the transfer fit never ended. libfmq returns `false` there;
  only the Rust signalling changes.
- **`rsbinder-fmq/c/rsbinder_fmq.h`'s internal helpers are
  `rsbfmq_internal_*`**, not `rsbfmq__*`, a name C++ reserves; the header
  states its stability (the C API is Provisional) and defines
  `RSBINDER_FMQ_H_VERSION` (1), raised with each change to the C API. A
  copy of the 0.12.0 header that calls an `rsbfmq__*` helper directly
  renames the call.

## Shared memory

- `rsbinder`'s shared memory maps through `shm::Mapping` and so has the same
  two refusals as `MessageQueue::attach` (*Fast Message Queue* above), both
  `BadValue`: `MappedHeap::from_fd` — and what maps a
  received fd through it: `SharedMemory::from_fd`, `Parcel::read_blob`, an
  `IMemory` from a peer — refuses an fd the kernel reports as a hugetlbfs
  file, and on a 32-bit target it and `MemoryHeapBase::new` without
  `FLAG_DONT_MAP_LOCALLY` refuse a region of more than `isize::MAX` bytes.
  0.12.0 passed both to `mmap`. A
  hugetlbfs mapping then could not be unmapped when the heap was dropped,
  and a region that large is more than the slices the heap's accessors
  build may span. AOSP's `MemoryHeapBase` and `SharedMemory` make ordinary
  memfd or ashmem regions, which are not refused. The `fstatfs` of the
  hugetlbfs item under *Fast Message Queue* is made here too, once for each
  mapping.
- **`shm::Mapping::map` refuses, with `BadValue`, a range that reaches past
  the end of a regular file** (a memfd is one). 0.12.0 mapped it, and the
  first access past the end raised `SIGBUS`; the refusal reaches whatever
  maps through it: `MessageQueue::attach`, `MappedHeap::from_fd` and so
  `SharedMemory::from_fd`, `Parcel::read_blob` and a received `IMemory`.
  An fd that is not a regular file (ashmem, a device) is not measured, and
  a failed `fstat` leaves the fd to `mmap` as before.

## `rsb_hub` and `rsbinder-tools`

- `rsb_hub` answers an `addService`, `registerForNotifications` or
  `registerClientCallback` whose binder it cannot link to death with
  `EX_ILLEGAL_STATE`, and AOSP's `servicemanager` message: "Couldn't link to
  death." for `registerForNotifications`, "Couldn't linkToDeath." for the
  other two. 0.12.0 answered the link's own status: `DeadObject` for a binder
  whose death notice the hub already holds, which is also what a caller
  sees when the hub itself has died. The call changes no registration in
  either release.
- `rsbinder-tools`: `config::Config` has a field `topics` (a
  `TopicPolicy`), `config::FileContents` the fields `global_topics` and
  `topic_rules`, and `config::ConfigError` the variants
  `DuplicateGlobalTopics` and `TopicPattern`, with or without the `topic`
  feature. All three are now `#[non_exhaustive]`: outside the crate a
  `Config` is made by `Config::default()` and assigning its fields (a struct
  expression, `..Config::default()` included, no longer compiles), and a
  `match` on `ConfigError` needs a wildcard arm. `PolicyError::EmptyPattern`
  reads "name pattern must not be empty" (0.12.0: "service name pattern
  must not be empty"), as `[[topic]]` names use it too.
  `rsb_hub` logs a loaded configuration as "N rule(s), M service
  declaration(s)" (0.12.0: "N rule(s) and M service declaration(s)"), and
  its supervisor's status line reads "serving; N rule(s), M service
  declaration(s)" (0.12.0: "serving; N rule(s), M declaration(s)").
  `rsb_service`'s hint after a denial reads "If the hub's policy is the
  reason, grant it in the hub's configuration ..." (0.12.0: "The service
  manager's policy denies this to uid N. ..."). The uid the hub judged is in
  the hub's message on the line above; it is not always `rsb_service`'s own
  uid.
- **`rsb_hub` tells an accessor by a declaration, not by its descriptor.**
  `getService2` and `checkService2` answer with the `Service::Accessor` arm
  for an instance whose `[[service]]` entry has an `accessor` key, and with
  the binder registered under the accessor name, as AOSP's servicemanager
  does for a VINTF `<accessor>` (CHANGELOG *Added*). 0.12.0 asked every
  binder `addService` received for its descriptor and answered with the
  accessor arm for one registered as `android.os.IAccessor`, under its own
  name. That
  binder is now an ordinary service: `try_get_service` of its name returns
  the `IAccessor` binder, not the bridged root. To keep the name, declare it
  as its own accessor (`name = "a.IFoo/default"`, `accessor =
  "a.IFoo/default"`); a `wait_for_service` of it that the registration
  notice wakes still returns the `IAccessor` binder, as with 0.12.0, since
  the notice carries the binder registered under the name. A name without
  `interface/instance` form cannot be declared and has to change. To follow
  Android, register the accessor under another name and declare that one.
  With an accessor declared,
  - a `getService2` / `checkService2` lookup judges `find` on the accessor
    name too, and so do the calls
    AOSP judges that way (`addService`, `registerClientCallback`,
    `tryUnregisterService` judge `add`; `registerForNotifications`,
    `unregisterForNotifications`, `isDeclared`, `getDeclaredInstances`,
    `updatableViaApex`, `getConnectionInfo` judge `find`);
  - a `getService2` lookup (not `checkService2`) that misses the accessor
    starts the instance's own `start`;
  - nothing registered under the accessor name is `Service::Accessor(None)`,
    which libbinder takes as not found and an rsbinder client follows to its
    process-local accessor providers, where 0.12.0 answered a null
    `ServiceWithMetadata`, on which libbinder too tried its process-local
    accessors; an rsbinder client falls back as it did with 0.12.0;
  - `listServices` and `rsb_service list` show the accessor name, and
    `register_for_notifications` of an instance whose accessor has another
    name is not told when the accessor registers, so `wait_for_service` of
    it polls;
  - `rsb_service dump manager` marks `accessor=yes` on a name a declaration
    names as an accessor (0.12.0 marked a binder registered as
    `android.os.IAccessor`), and lists the instance under *awaiting
    registration* while a client waits on it;
  - a client that uses only `getService` (code 0, the Android 15 and earlier
    protocols) gets what is registered under the instance name, judged on
    the instance name alone, and its miss still runs the instance's `start`.

  `--insecure-allow-all` reads no configuration, so under it no binder is an
  accessor. A hub run with it that served an accessor moves to `--config`
  with a file that grants everything (`[global] list = "any"`, a `[[rule]]`
  with `name = "*"`, `add = "any"` and `find = "any"`) and holds the
  `[[service]]` declaration, as `tests/policy/d8b-accessor.toml` does; a
  hub built with the `topic` feature also needs `[global] topics = "any"`
  and a `[[topic]]` with `name = "*"`, `advertise = "any"` and
  `subscribe = "any"`, as `tests/policy/topic/permissive-topic.toml` has,
  since a `[[rule]]` grants no topic permission. A configuration with an
  `accessor` key fails to load in 0.12.0's `rsb_hub`, which refuses unknown
  keys.
- **`rsb_hub` makes no two-way binder call.** Its threads run
  `CallRestriction::FatalIfNotOneway`, as AOSP's servicemanager does: a
  two-way call from a request handler panics before it is sent and the
  caller gets `UNKNOWN_ERROR`. A panic on any thread but the binder thread
  and a start thread aborts the hub (AOSP's servicemanager aborts on such a
  call from any thread). 0.12.0 ended only the panicking thread, and the
  work it did stopped with no error: retiring the registrations of dead
  binders, `onClients(false)`. With the `topic` feature a panic on the
  thread that sends the notices the registry owes a watcher aborts the hub
  too. Under systemd,
  `Restart=on-failure` brings the hub back up.
- `rsbinder-tools`: `config::Declaration` has a field `accessor`; a struct
  expression of it, or a pattern without `..`, outside the crate needs it. `config::ConfigError` has
  the variants `BadAccessor` and `DuplicateAccessor`.
- `example-hello`'s `rpc_accessor_register_interop_server` takes an
  optional fourth argument, the name to register the accessor under; it
  registers under the instance name without one, as before.
- **`notify::Notifier::from_environment` leaves `$NOTIFY_SOCKET` set**
  instead of removing it from the process environment, so
  `std::env::var_os("NOTIFY_SOCKET")` after the call still returns the
  socket (CHANGELOG *Fixed*). `config::SystemRunner` builds every command
  it spawns without the variable, whether or not the program called
  `from_environment`. 0.12.0's `SystemRunner` passed the process
  environment on, so in a program that did not call `from_environment` an
  `exec` start received the variable. A program that calls
  `from_environment` and spawns children itself — its own
  `config::ActivationRunner`, for one — calls
  `Command::env_remove("NOTIFY_SOCKET")` on each; a child that inherits the
  variable can report the program's unit ready or stopping.
- **A filtered `dump` of `rsb_hub` counts every withheld name**
  (CHANGELOG *Security*). `rsb_service dump manager <substring>` prints
  `hidden by policy: N name(s)` when N is above 0, with N the number of
  names, registered or awaited, that the policy keeps from the caller's
  `find`, whatever the substring. 0.12.0 counted only the withheld names
  the substring matched, and printed no such line when none did. A script
  that read the filtered count as the number of hidden names under that
  substring now reads the total; an unfiltered `dump` prints the same count
  as 0.12.0.
- **The return of a `dump` of `rsb_hub` is not the dump's end** (CHANGELOG
  *Fixed*). 0.12.0 wrote the dump before it replied. The hub now replies and
  writes on a thread of its own, and the dump ends when that thread closes
  the fd, so read to end of file: after `rsb_service dump manager > f`, `f`
  can still be growing. A `dump` during another is answered `WOULD_BLOCK`
  with nothing written, and `rsb_service` exits with `exit::ERR`; try again.
- **A service `rsb_hub` starts runs with no signal blocked** (CHANGELOG
  *Fixed*). 0.12.0's `exec` services started with `SIGHUP`, `SIGINT` and
  `SIGTERM` blocked, so one with no handler for them went on running through
  them. Now each of them ends it. A service that has to outlive one of them
  sets its own disposition for it.
- **The tools' stderr has a new form** (CHANGELOG *Changed*). A script that
  reads it matches the 0.13.0 form:

  | Output | 0.12.0 | 0.13.0 |
  | --- | --- | --- |
  | `rsb_device` error | `[<time> ERROR rsb_device] <message>` | `rsb_device: <message>` |
  | `rsb_device` symlink warning | `[WARN] /dev/<name> exists ...` | `rsb_device: warning: /dev/<name> exists ...` |
  | `rsb_service` with no `RUST_LOG` | rsbinder's error records, then its own report | its own report only |
  | `rsb_hub` failure to start | `rsb_hub: <message>`, lines as written | `[<time> ERROR rsb_hub] rsb_hub: <message>`, each later line indented by four spaces |
  | `rsb_hub` with no binder device | `Error: NameNotFound` | `rsb_hub: cannot open the binder device <path>: NameNotFound` and how to create it |
  | `rsb_hub --insecure-allow-all` | `rsb_hub: WARNING --insecure-allow-all: no access control. ...` and a log record | one `WARN` record: `rsb_hub: running with --insecure-allow-all; no access control is applied. ...` |

  When systemd connects `rsb_hub`'s stderr to the journal (`JOURNAL_STREAM`),
  each line starts with `<N>`, its syslog priority, and has no timestamp. A
  failure to start or the `--insecure-allow-all` warning that `RUST_LOG`
  filters out is written as plain text, with neither header nor prefix.
- **`rsb_device --group 4294967295` exits 1** (CHANGELOG *Fixed*), before it
  mounts binderfs or creates the device. chown(2) reads that id as "leave
  unchanged", so 0.12.0 changed nothing and exited 0. A script that passed
  it to keep the group drops `--group`; `--owner 4294967295` is refused the
  same way.
- **A digits-only group above 4294967294 is refused** (CHANGELOG
  *Migrating*). 0.12.0 took `4294967295` as a gid and looked a spec that does
  not fit in 32 bits, such as `4294967296`, up in the group database by name.
  `4294967295` is `(gid_t)-1`, which the kernel uses for no id and chown(2)
  reads as "leave unchanged", so no process has it as a gid.
  `nss::gid_for_group` now returns `NssError::OutOfRange` for both without a
  lookup: `rsb_hub` refuses a policy `group` of that form, and
  `rsb_device --group` exits 1. A group whose name is all digits is reached
  by its gid only. A `match` on `NssError` with no wildcard arm gets the new
  variant; `nss::MAX_ID` is the bound.
- **`rsb_hub` denies a caller whose uid it receives as 4294967295**
  (CHANGELOG *Security*). The binder driver gives that uid to every caller
  whose uid has no mapping in `rsb_hub`'s user namespace, which happens only
  when the hub runs in a user namespace and something outside it opens the
  device. 0.12.0 judged all of them as one uid; 0.13.0 denies each of their
  calls, under `"any"` and `--insecure-allow-all` too. Such a caller is
  served by a hub in its own namespace, or by mapping its uid into the
  hub's. A policy `uid` above 4294967294 no longer loads; remove it. The
  denial reads `rsb_hub refused <permission> on "<name>" for
  uid=4294967295 (pid=N): its uid has no mapping in rsb_hub's user
  namespace, ...`, not `policy denied ...`.
