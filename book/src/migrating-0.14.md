# Migrating from 0.13 to 0.14

Every change that can break a program built against rsbinder 0.13.0 or
`rsbinder-topic` 0.1.0, the version released with it: a compile error, a
different value on the wire, or behavior a running program can observe.
`rsbinder-topic` goes to 0.2.0 with this release, as its API breaks. The entries
that change the bytes between peers say so, under *Wire*.

The additions and fixes themselves are listed in
[`CHANGELOG.md`](https://github.com/hiking90/rsbinder/blob/master/CHANGELOG.md).

## rsbinder

- `try_get_interface_async`, `check_interface_async`,
  `wait_for_interface_async` and `get_interface_async` are `fn`s returning
  `impl Future + Send + 'static`, and the future no longer borrows `name`.
  Called while handling a transaction, they and `connect_async` do their binder
  work before they return, so a future that is never polled has still made the
  lookup.
- `connect_async` on a kernel endpoint initializes `ProcessState` and starts
  the binder thread pool when it is called, wherever it is called. Call
  `ProcessState::init` with your settings before it: afterwards, other settings
  return `BadValue`. The wait for the name still starts at the first poll.
- `TokioRuntime::block_on` runs the call through `block_in_place`, instead of
  panicking, inside a current-thread `Handle::block_on` and on a multi-threaded
  runtime's worker that entered a current-thread handle. From a current-thread
  runtime's own `Runtime::block_on` body or within a `LocalSet` it still panics,
  with `block_in_place`'s message.
- Stream `*_async` waits (a futex wait on the ring, and on RPC a wait that is
  bounded or may ping) run on threads of rsbinder's own. `max_blocking_threads`
  does not bound them, and they no longer panic outside a Tokio runtime. An RPC
  stream's binder calls stay on the blocking pool, and panic outside one.
- `Reconnecting::connected`, called while handling a transaction, returns a
  connection that is up. It returns `WouldBlock` only when it would have to
  wait.
- `Reconnecting::current`, `connected`, `wait_connected` and `with`, finding
  that an unwatched RPC peer has closed, go on before the session's death
  recipients have run. Those run on the session's reaper thread.
- `end` after an awaited ring `send_async` whose record failed other than by
  timing out sends the caller's end. In 0.13.0 it sent `EX_ILLEGAL_STATE` naming
  that item.
- An interface method named `shell_command` is refused, by `rsbinder-aidl` and
  by `#[rsbinder::interface]`: `Interface` now has an item of that name, and a
  second one on the interface's trait is ambiguous on `dyn IFoo` (E0034), as
  `dump` already was. Rename the method. AIDL's own spelling, `shellCommand`,
  is another name and is unaffected. A method named `dump_fd` is refused the
  same way: in 0.13.0 its generated code did not compile, for the same E0034.
- A service sent `SHELL_COMMAND_TRANSACTION` (`adb shell cmd <service>`)
  answers it. In 0.13.0 the transaction failed with `INVALID_OPERATION`, and
  `cmd` printed `Failure calling service`. Now the transaction succeeds, the
  caller's stderr gets `No shell command implementation.`, and the result
  receiver gets `INVALID_OPERATION`, unless the service implements
  [`Interface::shell_command`](./service-manager.md#shell-commands). A caller
  that is neither root nor the allowed uid is refused with `PERMISSION_DENIED`.
- `hub::ServiceManager` is `#[non_exhaustive]`. A `match` on the value
  `hub::default()` returns needs a `_` arm; one that names every variant of
  your build no longer compiles. An `if let` on one variant is unchanged.
- A type that implements the generated `hub::android_16::IServiceManager`,
  `IServiceManagerAsync` or `IServiceManagerAsyncService`, that is a service
  manager of your own, has one more method to implement:
  `checkServiceAccess(&CallerContext, name, permission)`, which
  `android-16.0.0_r3` appended. Return `Err(StatusCode::UnknownTransaction.into())`
  to answer as a service manager without the method does, or see
  [Asking for another process](./service-manager.md#asking-for-another-process)
  for what `rsb_hub` answers. Code that only calls a service manager is
  unaffected.
- `blob::Blob` is a struct. In 0.13.0 it was an enum, `Inline(Vec<u8>)` or
  `Shared { heap, len, mutable }`. Replace a `match` on it with its methods:
  `inline()` is `Some` for the inline form, and `len()`, `is_mutable()` and
  `mapped()` give what the `Shared` fields held. Code that took the inline
  `Vec` or the `Arc<MappedHeap>` by value copies instead: `to_vec()` or
  `read_into()` for the payload, `mapped()?.cloned()` for the mapping. A
  `Blob` can no longer be built by hand; `Parcel::read_blob` makes it.
- `Blob::mapped` returns `Result<Option<&Arc<MappedHeap>>>`: add a `?` in
  front of the `Option` you handled. `Parcel::read_blob` no longer maps a
  shared blob's region. The first `mapped` does and the blob keeps the
  mapping. A reader that calls `to_vec` or `read_into` makes no mapping of a
  memfd. `read_blob` checks the blob's shape: the tag, the kind of
  descriptor, that the region cannot shrink, that it holds the payload. It
  does not check that the region can be read. A region the kernel will not
  let your process read or map, such as a descriptor not open for reading or
  a mapping SELinux denies, is the error of the first `to_vec`, `read_into`
  or `mapped`. In 0.13.0 it was the error of `read_blob`, as it is of AOSP
  `Parcel::readBlob`. Code that treated a blob `read_blob` returned as
  readable handles the error of those three calls instead.
  `read_blob` does return `BadValue` for a `BLOB_ASHMEM_MUTABLE` blob whose fd
  reports that it takes no writable mapping: an fd not open `O_RDWR` (on macOS,
  one open `O_RDONLY`), a memfd sealed `F_SEAL_WRITE` or `F_SEAL_FUTURE_WRITE`,
  an ashmem region whose protection mask lacks `PROT_WRITE`. In 0.13.0 that was
  the error of the `mmap`; a writer that sends one sends
  `BLOB_ASHMEM_IMMUTABLE` instead.
- `Parcel::write_blob` can return an error it did not in 0.13.0. On Linux and
  Android it fills the region of a payload past `BLOB_INPLACE_LIMIT` with
  `pwrite(2)`, and a page the kernel does not give the region is that call's error:
  `NoMemory` for `ENOMEM`, the errno's status otherwise. In 0.13.0 the process
  ended with `SIGBUS`. Handle the error as any other from `write_blob`; the
  parcel holds nothing of the blob. A memory cgroup at its limit is not that
  case: there the kernel's OOM killer ends a process with `SIGKILL`, in 0.13.0
  and now.
- A blob of half a huge page or more (1 MiB where a huge page is 2 MiB) takes
  a region of whole huge pages where
  `/sys/kernel/mm/transparent_hugepage/shmem_enabled` is neither `never` nor
  `deny`. The region is up to twice the blob, and that is the size a reader's
  `fstat` on the fd reports; `Blob::len` is still the payload's. There is no
  switch for it in rsbinder. A region the kernel cannot back on this path ends
  the process with `SIGBUS`, as every shared blob did in 0.13.0. Budget a
  memory cgroup for the region, not the payload.
- `SharedMemory::from_fd`, on Linux and Android, adopts an fd open `O_RDONLY`
  with a read-only mapping: it returns `Ok`, and `is_read_only()` is `true`.
  In 0.13.0 it asked for a writable mapping and returned the error of that
  `mmap`, unless the fd was also write-protected (a write seal, an ashmem
  protection mask without `PROT_WRITE`). Reading a `SharedMemory` from a
  parcel goes through the same function. A receiver that writes to the region
  checks `is_read_only()` after adopting it; without the check, the failure it
  got at adoption is now `PermissionDenied` from `write_at`.

## `rsb_hub`

- An `exec` start that ends before any name it starts was registered holds the
  next start of that argv off: 1, 2, 4, 8, 16, then 30 seconds, by the count of
  such ends in a row. In 0.13.0 every lookup that missed ran the program again.
  A declaration that used `exec` to run a command on each lookup, with nothing
  registered, now runs it at most once per hold-off; a service that registers
  is unaffected. See
  [Declaring services](./service-manager.md#declaring-services).
- An `exec` program gets `SIGTERM` when `rsb_hub` ends, on Linux and Android.
  In 0.13.0 it went on running with no name, and the next hub's lookup started
  a second one. A service that must go on serving the binders its clients hold
  while the hub restarts is declared with a `systemd` start.
- The command-line tool `rsb_service` is named `rsb`: it asks the service
  manager and services questions and is not itself a service. Its subcommands,
  options and exit statuses are the same, so a script changes the name alone
  (`rsb_service list` becomes `rsb list`). No binary of the old name is
  installed. `cargo install` refuses to install `rsb` over a binary of that
  name another package installed. `rsb hub` and `rsb device` run `rsb_hub`
  and `rsb_device`, which are installed under their own names as before.
- `rsb dump NAME` hands the service a pipe and prints what it read
  once the service closes it. In 0.13.0 the service wrote to the command's
  stdout itself, so output appeared as it was written. A dump that has not
  ended in 10 seconds now prints what arrived and exits 2; `--timeout SECS`
  changes the 10. An argument `--timeout` meant for the service goes after
  `--`.
- A `[[rule]]` or `[[topic]]` whose `name` holds `{` or `}` fails the load, so
  `rsb_hub` does not start with it and a `SIGHUP` keeps the configuration it
  had. The one such pattern there is, `user/{uid}/*`, loads. In 0.13.0 a
  pattern with a brace loaded and matched no name, as no name holds one:
  remove the rule. `rsb_hub --check-config` reports it without starting the
  hub. See [Access control](./service-manager.md#access-control).
- `rsbinder_tools::config::NamePattern` has the variant `UserNamespace` and
  `config::PolicyError` the variant `UnsupportedPlaceholder`. Neither enum is
  `#[non_exhaustive]`, so a `match` that names every variant needs an arm for
  the new one, or a `_` arm.
- `config::Policy::group_could_grant` and
  `config::TopicPolicy::group_could_grant` take the caller's uid as a third
  argument: under `user/{uid}/*` no group lifts the deny of another uid's
  name, and the answer says so. Pass the uid the deny was judged for.
- `rsbinder_tools::nss::GroupCache` holds at most `GroupCache::MAX_ENTRIES`
  (4096) uids, the callers' and those `checkServiceAccess` was asked about.
  A read for a uid it does not hold, when it holds that many, empties it
  first, and each uid checked after that has its groups read from the name
  service again, once. In 0.13.0 an entry stayed until `clear`, which
  `rsb_hub` calls on `SIGHUP`. While the name service fails for a uid, or
  answers with part of its groups, the set read again is empty or smaller
  than the one emptied, and `rsb_hub` denies a caller that only a `group`
  grant allows, where in 0.13.0 the set read before the outage went on
  allowing it. A denial of that caller reads its groups again, at most once
  per `GroupCache::MIN_REVALIDATE` (15 s), and the caller is allowed from the
  read that returns the group. This takes more than 4096 distinct uids judged
  between two `SIGHUP`s: calling uids, and the uids a caller that holds the
  permission names to `checkServiceAccess`. A `user` or `uid` grant does not
  depend on the read: grant by one of those to a client that must keep its
  access through a name-service outage. Code that counts the calls of a
  resolver given to `GroupCache::with_resolver` sees a uid read more than
  once between two `clear`s past that many uids.

- `rsb_hub --topic-socket` and the `--topic-socket` option of
  `rsb_service topics` and `rsb_service topic` are gone, with
  [topics over a Unix socket](#topics-over-a-unix-socket). The feature `rpc`
  of `rsbinder-tools` no longer adds a mode to the hub, and
  `config::unused_on_a_topic_socket` is removed. Run the hub on a binder
  device.

The sections below are about `rsbinder-topic`.

## Topics over a Unix socket

The feature `uds` and everything behind it are removed: the modules `uds` and
`registry::uds` (`UdsResolver`, `UdsRegistry`, `SocketDir`, `ResolverOptions`,
`uds::serve`, `uds::status`), `SubscriberBuilder::connect` and `connect_with`,
the example `topic_uds`, the AIDL types `ITopicUdsRegistry`,
`ITopicAddressWatcher`, `TopicAddress` and `TopicAllocation`, and
`RegistryStats::pending`. A topic's names are those of a binder device: the
service manager's, or a registry's found through it.

There is no replacement for a name on a socket. Names on a socket could be made
to look like kernel binder's but not to behave as they do: a binder cannot
leave the RPC session it arrived on, and a caller is known per connection, not
per call. A program on a machine with no binder device that used `uds` has
these choices:

- Give the machine a binder device (`rsb_device`), which a container needs
  `CAP_SYS_ADMIN` and a device rule for, and use `rsb_hub`.
- Open an RPC session of your own to the publisher's socket and pass its
  `ITopic` binder to `SubscriberBuilder::subscribe`, which still takes one of a
  session that passes fds and has an incoming connection; see
  [A topic over an RPC session](./topics.md#a-topic-over-an-rpc-session).
- Stay on `rsbinder-topic` 0.1.0 with rsbinder 0.13.0. The removed code is at
  the tag `archive/topic-uds` of the repository.

`RpcProxy::__try_oneway`, `RpcServer::__limit_unpaid_addresses` and
`RpcTransport::__wait_for_room` of rsbinder, hidden and not part of its API,
are removed with it. A type that implements `RpcTransport` and defined
`__wait_for_room` drops that method.

## Making a publisher

`PublisherPolicy`, `PoolPolicy`, `Backpressure`, `Authorize`, `Publisher::new`,
`advertise` and `advertise_with` are gone, with no alias. A builder makes the
publisher, and a name is given after it:

| 0.1.0 | Now |
|---|---|
| `Publisher::new(&PublisherPolicy::default())` | `Publisher::<T>::events().build()` |
| `PublisherPolicy::ring_bytes` | `ring_bytes`, or `max_value_bytes` and `keep` |
| `PublisherPolicy::for_payload(max, depth)` | `max_value_bytes(max)` and `keep(depth)` |
| `max_subscribers`, `max_per_uid`, `authorize` fields | builder calls of the same names |
| `PoolPolicy` | `lend`, `max_loans`, `lend_keep`, `lend_huge_pages` |
| `Backpressure` | `lossless(timeout)`, `lossless_window(timeout, window)` |
| `Publisher::advertise(name, &policy)` | `build`, then `advertise_on(name, &ServiceManager)` |
| `Publisher::advertise_with(name, &policy, &resolver)` | `build`, then `advertise_on(name, &resolver)` |

A pool setting without `lend` is refused with `EX_ILLEGAL_ARGUMENT`.

**The default ring is 4 KiB, not 64 KiB.** A topic made with none of
`max_value_bytes`, `keep` and `ring_bytes` carries values of up to 2040 bytes,
where `PublisherPolicy::default()` carried 32760: a larger value now fails with
`PublishError::TooLarge`. With a sixteenth of the bytes, a subscriber that falls
behind loses records sooner, and a `lossless` publish waits sooner. Give
`max_value_bytes` the largest value the topic publishes, and `keep` the records
a subscriber may fall behind by. The ring is
`(keep + 1) × (max_value_bytes rounded up to 8, plus 8)` bytes and at least
4 KiB, with a `keep` of 0 counted as 1, and `max_value_bytes` taken as 8 when it
is not set and as 16 at least with `lend`.

## Making a subscriber

`SubscriberPolicy`, `Subscriber::request`, `NamedSubscriber::subscribe`,
`NamedSubscriber::subscribe_with` are gone, with no alias. `Subscriber::<T>::builder()` takes `start_at`, `wake`,
`max_ring_bytes` and `max_pool_bytes`, and subscribes in its last call:

| 0.1.0 | Now |
|---|---|
| `Subscriber::request` | `subscribe(&binder)` |
| `NamedSubscriber::subscribe` | `subscribe_named(name)` |
| `NamedSubscriber::subscribe_with` | `subscribe_named_on(name, &resolver)` |
| `uds::subscribe`, `uds::subscribe_with` | removed: [topics over a Unix socket](#topics-over-a-unix-socket) |

`Start::Latest` and `Start::Last` are now `Start::Next` and `Start::Newest`;
`Start::Oldest` keeps its name. The default start is the new `Start::Auto`,
which on an event topic is `Start::Next`, the 0.1.0 default.

On a 64-bit target a subscriber maps a ring of up to 256 MiB and a pool of up
to 1 GiB by default, up from 16 MiB and 256 MiB, so a publisher can make it
give up more address space, and make it read more pages into its resident
memory (about 1.25 GiB, from 272 MiB). The 32-bit defaults stay 16 MiB and
256 MiB.
`max_ring_bytes` and `max_pool_bytes` set the bound.

## Receiving

`try_latest`, `recv_latest` and the sample calls beside them, of a `Subscriber`
or a `NamedSubscriber`, on a topic that has ended, return the newest value the
subscriber has not returned and report the end on the next call. 0.1.0 reported
the end at once, and that value was not returned.

A subscriber with `Start::Newest` whose topic is closed as it subscribes returns
the topic's last value and then the end. 0.1.0 reported the end at once.

`recv_async` and `recv_sample_async` of a `Subscriber` or a `NamedSubscriber`,
with `Wake::Futex`, no longer need a Tokio runtime; 0.1.0 panicked outside one.
Their waits run on threads of rsbinder's own, which `max_blocking_threads` does
not bound. `RecvError::Runtime` with `ErrorKind::Other` now means no thread
could be started for the wait, where it meant the blocking pool did not run it.

A `NamedSubscriber` with `Start::Newest`, connected again to a publisher it read
before, starts at that publisher's newest record and steps over it when it is
the record returned last. 0.1.0 started at the next record, so a value published
while the name was elsewhere was never returned, and the subscriber got nothing
until the next publish. After a session over a socket ended, 0.1.0 started at the
newest record and could return the record it returned last again; it now steps
over that record.

A `NamedSubscriber` remembers the 170 publishers it connected to last. A
publisher connected to before those is read as one it never connected to, so a
record it returned can be returned again. 0.1.0 remembered every publisher until
a connection to it saw its end.

A dropped `Subscriber` tells its publisher at once (`ITopic.unsubscribed`), so
the publisher's count goes down without a publish; 0.1.0 waited for the next
publish or subscription. A reply the subscriber refuses tells the publisher
too.

## Implementing `ITopic` yourself

`ITopic` has two more methods, `unsubscribed` and `status`, and a type of the
application's own that implements it does not compile until it has them. Each
hands over to the `Acceptor` method of the same name, as `subscribe` hands over
to `accept`, and the type's `rsbinder::Interface::dump_fd` to
`Acceptor::dump_fd`, which writes the dump on a thread of its own:

```rust,ignore
impl rsbinder::Interface for Guarded {
    fn dump_fd(&self, fd: std::os::fd::OwnedFd, args: &[String]) -> rsbinder::Result<()> {
        self.acceptor.dump_fd(fd, args)
    }
}

impl ITopic for Guarded {
    // `r#subscribe` as before.
    fn r#unsubscribed(&self) -> BinderResult<()> {
        self.acceptor.unsubscribed();
        Ok(())
    }
    fn r#status(&self) -> BinderResult<TopicStatus> {
        self.acceptor.status()
    }
}
```

A type that implements `ITopic` only to check the caller needs none of this:
`PublisherBuilder::authorize` runs that check in the publisher's own binder.

`Acceptor::accept` is called in the handler of the subscription call, on the
thread the call arrived on. On a thread or task the handler started there is no
caller to read, and 0.1.0 took this process for it — `authorize` judged the
publisher's own uid. Such a call is refused with `EX_SECURITY` now; an
implementation that handed the request over calls `accept` first and hands over
what it returns.

`SubscriberInfo` has the fields `id` and `unwaited`; it is `#[non_exhaustive]`,
so only a pattern that names every field breaks. `Payload::type_name` reserves
the empty name, which `AnyType` sends, and a publisher of a type with it is
refused with `EX_ILLEGAL_ARGUMENT`.

## Wire

- **wire**: `TopicEndpoint` has a new last field, `topicKind`: `0` for an event
  topic and `1` for a state topic. The layout version is unchanged, so peers of
  either release subscribe to each other. A publisher built on `rsbinder-topic`
  0.1.0 sends no such field, and its topic is read as an event topic. A
  subscriber built on 0.1.0 ignores the field and reads a state topic as an
  event topic: with its default start, `Start::Latest`, it starts at the next
  record, so it does not get the current value as it subscribes, and it can
  receive `RecvError::Lagged`. A struct literal of `TopicEndpoint` names the
  field or ends in `..Default::default()`.
- A subscription whose `ITopic` reply has a `topicKind` other than `0` or `1`
  is refused with `BadValue`.
- **wire**: `SubscribeRequest` has a new last field, `flags`, and
  `TopicEndpoint` the last fields `id`, `flags` and `typeName`, in that order.
  `ITopic` has two more methods, `unsubscribed` (one way) and `status`, at AIDL
  index 1 and 2 (`FIRST_CALL_TRANSACTION + 1`, `+ 2`). The layout version is
  unchanged, so peers of either release still subscribe to each other. Against
  a publisher built on 0.1.0: `unsubscribed` and `status` are
  `UNKNOWN_TRANSACTION`, the first never seen by its one-way caller;
  `Subscriber::id` is `None` and `topic_type` the subscriber's own type name;
  an `AnyType` subscriber is refused with `BadType`; and an `unwaited`
  subscriber is refused with `InvalidOperation` by its own side, which then
  tells the publisher to take the subscription out. A subscriber built on 0.1.0
  sends none of the fields, and its drop is seen at the publisher's next
  publish. A struct literal of either parcelable names the fields or ends in
  `..Default::default()`.
