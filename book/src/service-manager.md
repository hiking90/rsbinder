# Service Manager (HUB)

The service manager is the central registry for Binder services. Every service
that wants to be discoverable by other processes registers itself with the
service manager under a well-known name, and every client that needs a service
looks it up by that name. In rsbinder, the service manager is referred to as
**HUB** and is accessed through the `rsbinder::hub` module.

On Linux, the HUB is provided by the `rsb_hub` binary that ships with the
`rsbinder-tools` crate. On Android, the system's native `servicemanager`
fulfills this role, and rsbinder talks to it using the same Binder protocol.

> **Note**: This chapter covers the **kernel-binder** service manager.
> The [RPC transport](./rpc-transport.md) (binder-over-socket) uses no
> service manager at all — `RpcServer::set_root` publishes the root
> binder directly and `RpcSession::get_root` fetches it. The Android
> 16 **Accessor** pattern bridges the two: a kernel-binder service of
> type `IAccessor` hands a client an RPC socket fd. See
> [RPC Transport](./rpc-transport.md#bridging-rpc-and-the-service-manager-the-accessor-pattern).

## Running the Service Manager (Linux)

Before any service can register or any client can perform lookups, the HUB
process must be running:

```bash
# Build and run the service manager, with no access control (development)
$ cargo run --bin rsb_hub -- --insecure-allow-all
```

`rsb_hub` opens the Binder device, becomes the context manager (handle 0),
and enters a loop that processes registration and lookup requests. It must
remain running for the lifetime of the system's Binder services.

**It also refuses to start without an access-control policy.** Every request
is denied unless a policy allows it, and `--insecure-allow-all` above is the
explicit opt-out for development. See [Access control](#access-control) for
how to write one.

### Running it under systemd

`rsb_hub` handles three signals: `SIGHUP` reloads the configuration in place,
and `SIGTERM` / `SIGINT` stop it cleanly — exiting 0 rather than dying by
signal, so a deliberate stop is distinguishable from a crash in the journal.

Use `Type=notify`. The HUB reports `READY=1` only once it holds handle 0,
which is the first instant a client can reach it; with `Type=simple` systemd
would consider the unit started as soon as `exec` returned, and every unit
ordered `After=` it would race the registry.

```ini
[Unit]
Description=rsbinder service manager
After=dev-binderfs.mount

[Service]
Type=notify
ExecStart=/usr/bin/rsb_hub --config /etc/rsbinder/hub.d
ExecReload=/usr/bin/rsb_hub --check-config --config /etc/rsbinder/hub.d
ExecReload=/bin/kill -HUP $MAINPID
Restart=on-failure

[Install]
WantedBy=multi-user.target
```

The first `ExecReload=` makes `systemctl reload` fail on a configuration that
does not load: systemd runs the lines in order and stops at the first that
fails, so the signal is not sent. Without it `kill` exits 0 whatever the hub
then makes of the files.

Its log goes to stderr, filtered by `RUST_LOG` (default `warn`). When systemd
connects stderr to the journal, `rsb_hub` leaves the timestamp to the journal
and marks each line with its level as a syslog priority, so
`journalctl -u <its unit> -p err` lists every error `rsb_hub` logs, a failure
to start included. Three outputs carry no priority and are stored at the
unit's default: a failure to start or the `--insecure-allow-all` warning
that the unit's `RUST_LOG` filters out, which `rsb_hub` writes as plain text
rather than drop, a command-line error from argument parsing, and a panic
message.

A binder device has exactly one service manager — the kernel enforces that,
not `rsb_hub` — so a second instance on the same device exits 1 and says so.
To run an independent one, give it its own device:
`sudo rsb_device other --group binder --mode 0660` then
`rsb_hub --device other`.

### When the hub restarts

The names, the notification callbacks and the client callbacks live in
`rsb_hub`'s memory and end with it. A hub that starts again knows the
configuration and nothing else:

| | After the hub restarts |
|---|---|
| A call on a binder a client already holds | Goes on: it never passed through the hub |
| A lookup of a service that was registered | Finds nothing until the service adds itself again |
| `register_for_notifications`, `hub::watch`, a wait | Registered with the hub that ended; the new one does not call it |
| A service's process | Still runs, under no name |

Neither `rsb_hub` nor the library puts a name back: a service registers when
it starts, so what puts the names back is starting the services again, and
that is the init system's to do. `rsb_hub` does not know a service's
program, user or sandbox; its unit does. Tie each service's unit to the
hub's:

```ini
[Unit]
Description=example service
Requires=rsb_hub.service
After=rsb_hub.service

[Service]
ExecStart=/usr/bin/exampled
```

| The service's dependency on the hub | When the hub is restarted, by `systemctl restart` or by `Restart=` after it was killed |
|---|---|
| `Requires=` or `PartOf=`, with `After=` | The service is restarted and registers again |
| `BindsTo=` | The service is stopped and **stays stopped**, unless it has a `Restart=` of its own |
| none | The service goes on running and has no name |

`Requires=` also starts the hub when the service is started; `PartOf=` does
not. A service started again drops the connections its clients held: a
client hears of it through [`link_to_death`](./callbacks-and-interfaces.md)
and finds the new one, which [`Reconnecting`](./reconnecting.md) does for it.

Another init system needs the same two things said in its own
configuration: the service starts after the hub, and a restart of the hub
restarts the service. Where nothing supervises the processes, as in a
container that runs the hub and its services by hand, restarting the hub
means restarting them too.

### Inspecting a running HUB

The `rsb` CLI, also from `rsbinder-tools`, is the Linux counterpart of
Android's `service` and `dumpsys -l`:

```bash
$ rsb list                                  # what is registered
$ rsb list --priority critical              # ... with one dump-priority class
$ rsb info                                  # ... and which pid owns each
$ rsb check com.example.IFoo/default        # is it up yet?
$ rsb wait com.example.IFoo/default --timeout 30   # hold a script until it is up
$ rsb declared com.example.IFoo/default     # is it even configured?
$ rsb instances com.example.IFoo            # every declared instance
$ rsb connection com.example.IFoo/default   # declared ip:port, if any
$ rsb dump manager                          # rsb_hub's own registry
$ rsb cmd com.example.IFoo/default status   # a service's own command line
```

`--priority` (`-p`) takes `all` (the default), `default`, `critical`, `high`,
`normal` or `proto`, the classes of Android's `service list`.

`rsb hub ARGS...` and `rsb device ARGS...` run `rsb_hub` and `rsb_device` with
those arguments, so one command name reaches the three programs. `rsb`
replaces itself with the other program, from the directory `rsb` is installed
in if it is there and from `PATH` otherwise: the pid, the signals and the exit
status are that program's, and `rsb hub --help` is `rsb_hub`'s help.

`dump manager` is the one with no Android equivalent — AOSP's
`servicemanager` does not implement `dump` at all, because on Android the
same questions are answered by `dumpsys`, `service list` and the init/VINTF
files:

```text
rsb_hub 0.14.0
uptime: 5124 s
access control: enforcing, 4 rule(s)
last reload: ok, 312 s ago
declarations: 2
death subscriptions: 3
refused lookups: 0

services (2):
  com.example.IFoo/default
    pid=92338 uid=973 dump_priority=0x8 lazy=no accessor=no
    clients=no guarantee_client=no callbacks: registration=0 client=0 age=5101s
  manager
    pid=92334 uid=973 dump_priority=0x8 lazy=no accessor=no
    clients=no guarantee_client=yes callbacks: registration=0 client=0 age=5124s

declared (2):
  com.example.IBar/default  start=exec registered=no outstanding=no failures=3 retry_in=4s
  com.example.IFoo/default  start=systemd registered=yes outstanding=no failures=0

awaiting registration (1):
  com.example.INope/default  callbacks: registration=1 client=0
```

`declared` is what is configured against what is up: for each `[[service]]`
the caller may `find`, its `start` (`exec`, `systemd` or `none`), whether its
name is registered now, and for one with a `start` whether a start is
outstanding (for `exec`, the program is running), how many `exec` starts in a
row ended with nothing registered, and how long the next is still
[held off](#declaring-services). A declaration the caller may not look up is
left out and not counted.

The last section is usually the one you came for: a name something is
waiting on that nothing has registered. Arguments narrow the listing by
substring (`rsb dump manager com.example`), and `dump` works on any
service, not just the HUB — it sends `DUMP_TRANSACTION`, which for an
rsbinder service lands in its `Interface::dump` implementation.

The service writes to a pipe that only `rsb` reads, as with
`dumpsys`: the command reads until the service closes its end, then prints.
Nothing appears before the dump has ended, and a pager on the command's
stdout cannot hold the service's write. If the dump has not ended after 10
seconds, or `--timeout SECS`, the command prints what arrived, says so on
stderr and exits `2`. That covers a service that is stopped and never takes
the call. A `--timeout` meant for the service's own dump handler goes after
`--`.

`wait NAME` returns once the name is registered, polling five times a second.
With `--timeout SECS` it exits `1` when the time passes first; without it, it
waits without end. It starts nothing unless given `--start`, which looks the
name up with `getService` and so starts a declared service that is down, as a
client's own lookup would. A name the policy does not let the caller `find`
exits `2` at once and says so, where `check` would answer "not registered";
so does a hub that cannot be reached, or one that goes away during the wait.

Exit status is the answer: `0` yes, `1` no, `2` the question could not be
answered (no service manager, or its policy denied it), so
`rsb check foo || start-foo` reads the way it looks. `rsb` is
an ordinary binder client, so the HUB's policy applies to it like anything
else — `list` and `info` need `list`, and every name they report is
filtered by `find`; `dump <name>` needs `find` on `<name>`, and for
`manager` also `list`. In `dump manager`, `find` filters the names and
each name's fields; the totals — the rule and declaration counts,
`death subscriptions`, `hidden by policy`, and the
[topic registry](#topic-names)'s line with its counters — go to every
caller that holds `list`.

### Shell commands

`rsb cmd NAME ARGS...` is Android's `cmd`: it hands the service a
command line and this terminal's stdin, stdout and stderr, the service
interprets the arguments inside its own process, and its answer is the exit
status. A service gets an operator's command line this way without a method
in its AIDL interface. The service implements `Interface::shell_command`:

```rust,ignore
use std::io::Write;
use rsbinder::shell::ShellCommand;

impl rsbinder::Interface for MyService {
    fn shell_command(&self, cmd: &ShellCommand) -> rsbinder::Result<i32> {
        match cmd.args().first().map(String::as_str) {
            Some("status") => {
                writeln!(cmd.stdout(), "connections: {}", self.connections())?;
                Ok(0)
            }
            _ => {
                writeln!(cmd.stderr(), "usage: status")?;
                Ok(1)
            }
        }
    }
}
```

The same handler answers `adb shell cmd <name> status` on Android, and
`rsbinder::shell::run` is the caller's side for a program of your own,
against rsbinder, C++, NDK and Java services alike.

- **Who may call.** rsbinder refuses a caller before the handler runs unless
  it is root or, on Android, the shell uid (2000), and elsewhere the uid the
  service runs as. The handler can narrow that with
  `cmd.calling_uid()`. The handler runs with the service's privileges on
  arguments the caller chose, so treat them as input.
- **Exit status.** Once `rsb` has parsed `cmd` and `NAME`, it exits
  with the handler's `Ok(code)` for 0 to 254. Everything else from there on is
  255 with a line on stderr saying which: the name is not registered, the
  service refused the caller, it has no shell command, it died, or it returned
  an error or a code outside that range. This differs from the other commands'
  `1` and `2`, which a handler returns itself. A command line `rsb`
  itself refuses (no `NAME`, an unknown option before `cmd`) exits `2` with a
  usage message, as for every other command, so that `2` is also what a
  handler returning 2 exits with. After `cmd`, a word that is not an
  option `cmd` takes is `NAME` even when it starts with `-`:
  `rsb cmd --alow-open foo` looks up a service named `--alow-open`
  and exits 255. It differs from AOSP `cmd` too, which exits
  20 for a missing service and otherwise with the low 8 bits of the status or result (a result of 256
  is 0 there): a script that branches on `adb shell cmd`'s status sees 255
  for all of those here.
- **Everything after `NAME` is the service's**, options of `rsb`
  included: `rsb cmd foo --help` asks `foo` for help.
- **The handler holds a binder thread** until it returns, and reads the
  terminal directly, so a command may prompt. Leaving the caller with Ctrl-C
  does not stop the handler. There is no timeout: run the command under
  `timeout(1)` where one is needed.
- **Files.** A handler that takes a file name asks the caller to open it
  (`cmd.open_file(path, "r")`), so the path is the operator's, relative to
  the operator's directory, and opened with the operator's access.
  `rsb cmd` does that for a service running as the same uid. For a
  service of another uid it refuses and says so, since the service would be
  reading or truncating files with the caller's access (as root, any file);
  `--allow-open` before `NAME` permits it.

## Registering a Service

To make a service available to other processes, create a Binder object and
register it with `hub::add_service`:

```rust
use rsbinder::*;

// Create the Binder service object
let service = BnMyService::new_binder(MyServiceImpl);

// Register it under a descriptive name. `add_service` accepts anything
// convertible into `SIBinder`, so the typed `Strong<dyn IMyService>` can
// be passed directly — no `.as_binder()` needed.
hub::add_service("com.example.myservice", &service)?;
```

The name passed to `add_service` is the identifier that clients will use to
find the service.

### Registration Rules

The service manager enforces several constraints on service names. These
checks are applied **by the service manager process** (`rsb_hub` on Linux,
`servicemanager` on Android) — the `rsbinder` library itself does not validate
the name on the client side, so the failure surfaces as a `Status` error from
the IPC call rather than a local compile-time or pre-flight check.

- **Maximum length**: 127 characters. Names of 128 characters or longer are
  rejected.
- **Allowed characters**: Alphanumeric characters, dots (`.`), underscores
  (`_`), hyphens (`-`), and forward slashes (`/`). Special characters such as
  `$` are not allowed.
- **Non-empty**: An empty string is rejected.
- **Overwrite rules**: Re-registering the *same* binder under a name, or
  replacing a registration from the *same UID* (e.g. a restarted service
  process), is always allowed. However, `rsb_hub` **rejects** an attempt by a
  different UID to overwrite an existing name with a different binder — a
  likely service-name hijack — unless it was started with the opt-in
  `--allow-cross-uid-overwrite` flag.

```rust
let service = BnFoo::new_binder(FooImpl {});

// Empty names are rejected
assert!(hub::add_service("", &service).is_err());

// Valid name
assert!(hub::add_service("foo", &service).is_ok());

// Maximum length (127 characters)
let long_name = "a".repeat(127);
assert!(hub::add_service(&long_name, &service).is_ok());

// Too long (128 characters)
let too_long = "a".repeat(128);
assert!(hub::add_service(&too_long, &service).is_err());

// Special characters are rejected
assert!(hub::add_service("happy$foo$fo", &service).is_err());
```

## Looking Up Services

rsbinder provides a family of lookup functions. They differ only in *how they
wait* and *how they encode "not registered"* — pick by what your client needs:

| Function | Waits? | Returns | Not registered |
|---|---|---|---|
| `wait_for_interface::<T>` | blocks until registered | `Result<Strong<T>>` | *blocks* |
| `wait_for_service` | blocks until registered | `Option<SIBinder>` | *blocks* |
| `check_interface::<T>` | no | `Result<Strong<T>>` | `Err(NameNotFound)` |
| `check_service` | no | `Option<SIBinder>` | `None` |
| `try_get_interface::<T>` | no | `BinderResult<Option<Strong<T>>>` | `Ok(None)` |
| `try_get_service` | no | `BinderResult<Option<SIBinder>>` | `Ok(None)` |

Every `hub::try_*` call returns the service manager's `Status` as its error
(`BinderResult`), so a refusal keeps its exception (`EX_SECURITY`, …); `?`
turns it into a `StatusCode` where one is needed.

The three awaitable ones live at the crate root rather than in `hub`, because only they
have to be awaited (the `tokio` feature, on by default):

| Function | Waits? | Returns | Not registered |
|---|---|---|---|
| `wait_for_interface_async::<T>` | awaits until registered | `Result<Strong<T>>` | *awaits* |
| `check_interface_async::<T>` | no | `Result<Strong<T>>` | `Err(NameNotFound)` |
| `try_get_interface_async::<T>` | no | `BinderResult<Option<Strong<T>>>` | `Ok(None)` |

> **Removed in 0.11.0**: `hub::get_service` and `hub::get_interface` are
> gone (deprecated in 0.10.0) because their wait behavior was inconsistent
> across Android versions. `try_get_service` / `try_get_interface` issue the
> same `getService` wire call; use `wait_for_service` / `wait_for_interface`
> to block until the service appears, or `check_service` / `check_interface`
> for a non-blocking lookup that does not start a lazy service — except on
> Android 15 `r6`+ (the `android_15` protocol), where `checkService` returns
> a union rsbinder does not parse, so `check_service` routes through
> `getService` and does start one.

### Blocking, Type-Safe Lookup with `wait_for_interface`

The most common client pattern is `hub::wait_for_interface`, which blocks
until the service is registered and casts it to the expected AIDL interface
type in one step — the equivalent of AOSP's `waitForService`:

```rust
let service: rsbinder::Strong<dyn IMyService::IMyService> =
    hub::wait_for_interface("com.example.myservice")?;

// Now call methods directly on the typed proxy
let result = service.some_method()?;
```

The wait is unbounded: it returns when the service appears, and fails only
if the service manager itself is unreachable or refuses to watch the name
(an invalid name, or a policy that denies `find`). `hub::wait_for_service_timeout`
and `hub::wait_for_interface_timeout` are the same wait with a bound. The wait is event-driven
(registration-callback based) when the process runs a binder thread pool
(`ProcessState::start_thread_pool()`); without one it degrades gracefully to
~1-second polling.

### The same wait from async code

`rsbinder::wait_for_interface_async` is the awaitable form — same contract, same
event-driven wake, and it can be given up on:

```rust
let service = tokio::time::timeout(
    Duration::from_secs(5),
    rsbinder::wait_for_interface_async::<dyn IMyService::IMyService>("com.example.myservice"),
).await??;
```

`timeout` is `tokio/time`, which rsbinder's `tokio` feature does not enable;
declare it on your own `tokio` dependency.

Dropping the future (a `timeout` that expires, a `select!` arm that loses) ends the wait
and unregisters the callback it placed with the service manager. Do **not** hand-roll it as
`spawn_blocking(hub::wait_for_interface)`: dropping that future only detaches the
`JoinHandle`, leaving a blocking-pool thread waiting for a service nobody is waiting for
any more.

Inside a transaction handler none of that applies: there the wait runs inline on the handler's
binder thread, the `timeout` never fires, and the handler holds its thread until the service
appears. Use a `try_get_interface_async` loop under the `timeout` there (see
[Migrating from 0.12 to 0.13](migrating-0.13.md)).

Each outstanding wait holds one thread of the same `spawn_blocking` pool your outbound
calls go through, so this is for the handful of waits a process does at start-up — not for
polling a name in a loop.

`hub::wait_for_service` is the untyped variant — it returns
`Option<SIBinder>` when you need the raw handle (for example, to inspect the
descriptor or pass it to another API):

```rust
if let Some(binder) = hub::wait_for_service("com.example.myservice") {
    println!("Found service with descriptor: {}", binder.descriptor());
}
```

### Non-Blocking Check with `check_service` / `check_interface`

`hub::check_service` returns immediately, with `None` if the service is not
(yet) registered:

```rust
let binder: Option<SIBinder> = hub::check_service("com.example.myservice");
if binder.is_some() {
    println!("Service is available");
} else {
    println!("Service is not yet registered");
}
```

The typed counterpart `hub::check_interface` casts in one step and returns
`Err(StatusCode::NameNotFound)` immediately when the service is absent.

### Error-Preserving Lookup with `try_get_service` / `try_get_interface`

`check_service` folds "not registered" and "service manager unreachable"
into the same `None`. When you must tell those apart, use
`hub::try_get_service` (or the typed `hub::try_get_interface`), which
returns `BinderResult<Option<_>>`: `Ok(None)` means the service is not
registered, while `Err(status)` means the lookup itself failed (a transport
failure, or the service manager's refusal with its exception):

```rust
match hub::try_get_service("com.example.myservice") {
    Ok(Some(binder)) => println!("found: {}", binder.descriptor()),
    Ok(None) => println!("service not registered"),
    Err(err) => println!("service manager unreachable: {err:?}"),
}
```

## Listing Registered Services

To enumerate all services currently registered with the HUB, use
`hub::list_services` with a dump priority flag:

```rust
let services = hub::list_services(hub::DUMP_FLAG_PRIORITY_DEFAULT);
for name in &services {
    println!("Available: {}", name);
}
```

The dump priority flag filters which services are returned. The most commonly
used flags are:

| Flag                          | Description                              |
|-------------------------------|------------------------------------------|
| `DUMP_FLAG_PRIORITY_DEFAULT`  | Services with default priority           |
| `DUMP_FLAG_PRIORITY_HIGH`     | High-priority services                   |
| `DUMP_FLAG_PRIORITY_CRITICAL` | Critical system services                 |
| `DUMP_FLAG_PRIORITY_NORMAL`   | Normal-priority services                 |
| `DUMP_FLAG_PRIORITY_ALL`      | All services regardless of priority      |

`list_services` reports an unreachable or unwilling service manager as an
empty list. When you need to tell "nothing is registered" from "the policy
denied this caller", use `hub::try_list_services`, which returns
`Result<Vec<String>, Status>` and preserves the `EX_SECURITY` status — and
its message — that `rsb_hub` sends on a denial. The same pairing exists for
`is_declared` / `try_is_declared`, `get_declared_instances` /
`try_get_declared_instances`, `get_connection_info` /
`try_get_connection_info`, and `get_service_debug_info` /
`try_get_service_debug_info`. This is exactly what `rsb` uses to
report a denial as a denial.

## Service Notifications

You can register a callback that fires whenever a service with a particular
name is registered (or re-registered). This is useful for clients that start
before the service they depend on is available.

### Defining a Callback

Implement the `hub::IServiceCallback` trait:

```rust
struct MyServiceCallback;

impl rsbinder::Interface for MyServiceCallback {}

impl hub::IServiceCallback for MyServiceCallback {
    fn onRegistration(
        &self,
        name: &str,
        service: &rsbinder::SIBinder,
    ) -> rsbinder::BinderResult<()> {
        println!("Service registered: {name}");
        Ok(())
    }
}
```

### Registering and Unregistering

Wrap the callback in a Binder object and pass it to the HUB:

```rust
let callback = hub::BnServiceCallback::new_binder(MyServiceCallback);

// Start receiving notifications
hub::register_for_notifications("com.example.myservice", &callback)?;

// Later, when notifications are no longer needed
hub::unregister_for_notifications("com.example.myservice", &callback)?;
```

The callback will be invoked each time a service matching the given name is
registered, including if it is re-registered after a restart.

> **Thread pool required.** `onRegistration` arrives as an inbound binder
> transaction, so it never fires unless the client is running one.

## Checking if a Service is Declared

`hub::is_declared` checks whether a service name has been declared in the
system's service configuration (VINTF manifest on Android). This is distinct
from whether the service is currently running:

```rust
let declared = hub::is_declared("com.example.myservice");
if declared {
    println!("Service is declared in the manifest");
} else {
    println!("Service is not declared");
}
```

On Linux with `rsb_hub`, it answers from the `[[service]]` declarations
([below](#declaring-services)). On Android, it reflects the device's
hardware interface declarations.

## Debug Information

For diagnostics, `hub::get_service_debug_info` returns metadata about every
registered service, including its name and the PID of the process hosting it:

```rust
let debug_info = hub::get_service_debug_info()?;
for info in &debug_info {
    println!("Service: {} (pid: {})", info.name, info.debugPid);
}
```

The returned `ServiceDebugInfo` struct has two fields:

- `name` (`String`) -- the registered service name.
- `debugPid` (`i32`) -- the PID of the process that registered the service.

This feature is available on Android 12 and above. On Android 10 and Android 11,
calling `get_service_debug_info` returns an error.

`get_service_debug_info` flattens the service manager's `Status` into a
`StatusCode`, which turns a policy denial into an anonymous
`FailedTransaction`. `hub::try_get_service_debug_info` keeps the `Status`,
message included.

## Access control

`rsb_hub` gates every entry point on a policy. There is no permissive
default: a name with no matching rule is denied, a rule that does not mention
a permission denies it, and a policy that fails to load stops the process
from starting.

### Why it does not use SELinux

Android's `servicemanager` gates the same three permissions through SELinux.
SELinux is not present on every Linux distribution and does not exist on
macOS, so it cannot be the basis of the model here — and it does not need to
be. Android's policy *model* is SELinux-independent:

```text
(caller identity, service name) -> {add, find, list}
```

SELinux is only one way of expressing "caller identity". `rsb_hub` keeps the
model and swaps that identity for **uid**, which every platform reports and
the binder driver fills in itself (`sender_euid`) at transaction time —
unforgeable and not racy. This is the same conclusion D-Bus reached for the
same problem: uid/group policy files as the portable base, with an LSM as an
optional overlay rather than a prerequisite.

Note what is *not* used: **pid**. Pid reuse races make every pid-derived
attribute (`/proc/<pid>/exe`, cgroup, systemd unit) unsound as an
authorization key — which is why AOSP calls its own field `debugPid`. Groups
are usable because resolving uid → groups through NSS is race-free.

### Permissions

| Permission | Gates |
|---|---|
| `add` | `add_service`, `register_client_callback`, `try_unregister_service` |
| `find` | `check_service`, `wait_for_service`, `try_get_service`, `register_for_notifications`, `unregister_for_notifications`, `is_declared`, `get_declared_instances`, `updatableViaApex`, `get_connection_info`, and the per-name filtering of the two `list` calls |
| `list` | `list_services`, `get_service_debug_info`, the `dump` of `manager` — a single global gate, since there is no name to scope it to |

A denied **lookup** is reported as "not registered" rather than as an error.
That matches AOSP (`getService` returns ok regardless of result) and keeps a
denied caller from using the error to probe which names exist. Every other
denial returns `ExceptionCode::Security`.

The caller is told nothing; the operator is. The hub logs a denied lookup at
`warn` with the name and the caller's uid and pid, once a minute for each
uid and name, and the line says how many more it left out. A caller that
asks for a new name each time gets a line for 8 names a minute. The dump's
`refused lookups:` line counts every one since the hub started, logged or
not. So a client that cannot find a service that is registered shows up in
the log as a denial, not as a missing service.

The two `list` calls apply *both* gates: the caller must be allowed to
enumerate at all, and each name it would learn about must be one it may
`find`. A name you cannot look up is a name you do not get told about.

### Asking for another process

A process that calls the service manager on behalf of others, a proxy or a
gateway, can ask what one of them may do before it acts for it. This is
AOSP's `checkServiceAccess`, in `servicemanager` from `android-16.0.0_r3`:

```rust,ignore
use rsbinder::hub::{self, CallerContext, ServicePermission};

let client = CallerContext { sidName: String::new(), debugPid: pid, uid: uid as i32 };
match hub::try_check_service_access(&client, "com.example.IFoo/default", ServicePermission::Find) {
    Ok(true) => { /* the client may look the name up */ }
    Ok(false) => unreachable!("a refusal is an error"),
    Err(status) => eprintln!("{status}"),
}
```

```bash
$ rsb access 1000 find com.example.IFoo/default
uid 1000 find com.example.IFoo/default: allowed
```

`rsb access` exits 0 when the uid may, 1 when it may not, and 2 when the
question got no answer. `--sid CONTEXT` sets `sidName` and `--pid PID` sets
`debugPid`; without them they are empty and 0. An Android `servicemanager`
judges the context, so a question put to one needs `--sid`.

The answer is `true` or an error, never `false`. Three refusals share
`ExceptionCode::Security` and differ in their message:

| Refusal | `rsb access` |
|---|---|
| The identity asked about does not hold the permission | exit 1 |
| The asking process does not hold the permission on that name itself, so it may not ask | exit 2 |
| An argument is empty | exit 2 |

The second is what keeps the call from being a way to read the policy: a
process learns only about permissions it holds. AOSP has no separate
permission for asking and neither has `rsb_hub`.

`rsb_hub` judges the **uid**, by the same rules as the call asked about: a
`find` or `add` also needs the name's declared accessor, a reserved name is no
`add`, and a uid with no mapping is refused. `debugPid` is written to the log
and not judged, as in AOSP. `sidName`, which AOSP judges and requires, is
required by `rsb_hub` only on a host with SELinux, where callers have one, and
is not judged. For `list` the name is required and plays no part.

An Android 16 `servicemanager` of `r1` or `r2` does not have the method and the
call fails with `StatusCode::UnknownTransaction`. The two releases share SDK
version 36, so the call itself is how a client tells.

### Policy files

`rsb_hub --config <PATH>` takes a `.toml` file or a directory of them
(default: `/etc/rsbinder/hub.d`). A directory is read as every `*.toml` in
it whose name does not start with `.` (editor lock and backup files), sorted
by file name — so `10-`/`20-` prefixes control precedence the way they do in
any other `.d` directory.

```toml
# /etc/rsbinder/hub.d/10-example.toml

[global]
# Who may enumerate service names at all. Omitted means nobody.
list = { group = ["binder-admin"] }

[[rule]]
name = "com.example.*"                       # trailing `*` only
add  = { user = ["exampled"] }
find = { group = ["example-clients"], uid = [0] }

[[rule]]
name = "*"
add  = "none"
find = "none"
```

A subject is the union of `uid` (numeric), `user` (resolved through NSS at
load time), and `group` (matched against the caller's primary *and*
supplementary groups). The shorthands `"any"` and `"none"` are also accepted;
`"any"` must be written out, since an omitted key always means deny.

A `uid`, or a digits-only `group`, above 4294967294 is refused at load time.
`4294967295` is `(uid_t)-1`, which the binder driver reports as the uid of
every caller whose uid has no mapping in `rsb_hub`'s user namespace (a hub in
a container, called from outside it). Such callers cannot be told apart, so
`rsb_hub` denies them every call, under `"any"` and `--insecure-allow-all`
too, as it denies an RPC peer with no uid.

**The first rule whose `name` matches decides**, and evaluation stops there —
a later rule never widens what an earlier one refused. That makes the rule
governing any given name unique and greppable, which is worth more in a
security file than the extra expressiveness of last-match-wins. Put
catch-alls last.

Patterns support a trailing `*` and nothing else. A leading or interior `*`
is rejected at load time rather than silently matching nothing.

One pattern is spelled differently: `user/{uid}/*`, the names each uid has to
itself.

```toml
[[rule]]
name = "user/{uid}/*"
add  = "any"
find = "any"
```

The rule matches every name that starts with `user/<digits>/`, and grants one
only to the caller whose uid those digits spell: uid 1000 may add and find
`user/1000/player`, and nobody else may, uid 0 included. `add` and `find`
narrow that further, to a group for instance. Because the rule matches another
uid's names and refuses them, a catch-all after it does not grant them; put it
before any rule that would. The digits are the uid as it prints in decimal, so
`user/01000/player` is nobody's. `{` and `}` are rejected at load time in any
other pattern, and `[[topic]]` rules take the same one.

### Reloading

`SIGHUP` reloads the policy in place:

```bash
$ sudo kill -HUP "$(pidof rsb_hub)"
```

A reload that fails to parse or resolve **keeps the policy already in
force** and logs the error. Dropping to deny-all would take the machine's IPC
down over a typo; falling back to permissive would be worse. The signal's
sender is told nothing, so check the files first:

```bash
$ rsb_hub --check-config --config /etc/rsbinder/hub.d
rsb_hub: /etc/rsbinder/hub.d loads: 3 rule(s), 1 service declaration(s)
```

`--check-config` loads the configuration as a start or a reload would and
exits 0 if it loads, 1 with the error if not. It opens no binder device,
so it runs beside a serving hub. Run it as the hub's user: whether
a file is trusted depends on who reads it. A file can still change between
the check and the signal, so the hub also keeps the outcome of its last
reload: `rsb dump manager` prints `last reload: ok, N s ago` or
`last reload: FAILED N s ago`, and under systemd the unit's status line says
the same. The dump leaves the error itself to the log, as a parser's message
can quote the file and a dump takes `list` only. The reload also
drops the memoized uid → groups sets, so group-membership changes take effect
with it. A group *added* to a caller is also picked up without a reload — a
call that a group rule denies re-reads the name service, at most once every
15 s per uid. A *removed* group keeps granting until the reload: a re-read
only adds groups, because an answer read while a backend (e.g. sssd) is down
can lack some and looks the same as a complete one.

### Layers underneath

The policy is the second of two gates. The first is the binder device node
itself: binder has no in-kernel access control of its own, so
`/dev/binderfs/<name>` decides who can speak binder *at all*. `rsb_device`
creates it `0600` (root only) and takes `--group` / `--mode` to widen that
deliberately — the same model as `/dev/kvm` being `0660 root:kvm`:

```bash
$ sudo groupadd -f binder
$ sudo usermod -aG binder "$USER"
$ sudo rsb_device binder --group binder --mode 0660
```

`--owner USER` (a name, or a numeric uid) gives a device to one user at the
default `0600`:

```bash
$ sudo rsb_device binder-alice --owner alice
```

A device that was in use keeps its first service manager's uid in the kernel
and its open descriptors, so it moves to another owner by `rm` and a second
`rsb_device`, not by a rerun with another `--owner`.

That uid is the effective uid of whichever process first became the device's
context manager, and with `--mode 0660` any member of the group can open the
device and take that role before `rsb_hub` does. From then on the kernel
refuses every other uid, `rsb_hub`'s included, until the device is removed.
So create the device and start `rsb_hub` in one ordered step (one unit, or a
unit `After=` the one that runs `rsb_device`), before anything else on the
machine can open it. When it is refused, `rsb_hub` says which case it is in:

| The kernel's answer | What `rsb_hub` reports |
| --- | --- |
| `EBUSY` | a service manager is running on the device now |
| `EPERM` | none is running, but one ran before as another uid; the message names `rsb_hub`'s uid and the `rm` and `rsb_device` commands that make the device again |
| anything else | neither of the two; a security module refusing `set_context_mgr` is the usual cause |

An LSM (SELinux, AppArmor) can sit on top as a third, AND-ed layer where the
platform provides one, but it is never what makes the first two unnecessary.

### Topic names

Built with its `topic` feature (`cargo build -p rsbinder-tools --features
topic`, off by default while `rsbinder-topic` is Experimental), `rsb_hub`
serves a registry of topic names under `rsbinder.topic.registry` (see
[Topics](./topics.md#a-registry-of-topic-names)). It registers the registry
before it reports `READY=1`. A client reaches the registry by looking its name
up, so the `[[rule]]` that covers `rsbinder.topic.registry` decides who may
use the registry at all, and the topic rules decide what each caller may do
there. They sit in the same files:

```toml
[global]
# Who may list topic names at all. Omitted means nobody.
topics = { group = ["sensors"] }

[[topic]]
name = "sensors.*"
advertise = { user = ["sensord"] }
subscribe = { group = ["sensors"] }
```

| Permission | Gates |
|---|---|
| `advertise` | giving a name to a topic (`advertise`); taking it back needs the uid and the topic that hold the name instead |
| `subscribe` | `lookup` and `watch`, and every notice a watch is sent |
| `list` (`[global] topics`) | `list` — a single global gate; the names it returns are filtered by `subscribe` too |

`[[topic]]` patterns, subjects and order work as `[[rule]]`'s do: the first
rule whose `name` matches decides, and a name no rule covers is denied.
Topic names are a namespace of their own: a `[[rule]]`, `name = "*"`
included, grants no topic permission. `[global] topics` may be set in one
file only, as `list`. Unlike `find` for a registration callback, which is
judged once when the callback is registered, `subscribe` is judged again for
every notice: a reload that takes it away stops a watch's notices and keeps
the watch, and one that gives it back lets the next notice through. Under
`--insecure-allow-all` every topic call from a caller with a uid is allowed.

Give the registry's own name a `[[rule]]` too, or nobody finds it. A client that
cannot find it gets `NameNotFound` from `RegistryResolver::find`, the answer for
a hub with no registry at all, so a hub whose `[[topic]]` rules have no such
`[[rule]]`, or one with no `find`, logs a warning as it loads and reloads:

```toml
[[rule]]
name = "rsbinder.topic.registry"
find = "any"

[[topic]]
name = "sensors.*"
advertise = { user = ["sensord"] }
subscribe = { group = ["sensors"] }
```

The name `rsbinder.topic.registry` is reserved: such a hub refuses it to
every `add` a client asks for (`add_service`, `register_client_callback`,
`try_unregister_service`) with `ExceptionCode::Security`, whatever the policy
says, under `--insecure-allow-all` and `--allow-cross-uid-overwrite` too.
Otherwise a process granted `add` on it could put its own registry in the
hub's place, and every client would get the topics that process chose.

A hub built without the feature refuses a file that holds `[[topic]]` or
`[global] topics`: it does not start, and a `SIGHUP` keeps the policy
already in force. On such a hub `rsbinder.topic.registry` is an ordinary
service name, so a policy should grant no `add` on it.

`rsb dump manager` adds a line on the registry, whether its name
holds it and how many topic rules are in force, and its counters as
`key=value` (`notices_failed` counts the sends of a notice that failed, for
want of room or otherwise, those sent again included).

### What a caller can hold the hub up with

`rsb_hub` serves every caller on one binder thread, as Android's
`servicemanager` does, so a call it waited in would hold up every other,
lookups included. It makes no call that waits for an answer. It runs under
`CallRestriction::FatalIfNotOneway`, as `servicemanager` does: a two-way
call panics before it is sent. The calls it sends are oneway notices:
`onRegistration` to a `register_for_notifications` callback, `onClients` to
a `register_client_callback` callback, and with the `topic` feature the
registry's notices to watchers.

Reading a binder from a call's arguments, or casting it to an interface,
sends nothing to the process that binder lives in: rsbinder asks a binder
for its interface descriptor only when something first needs it, as
libbinder does, and the hub needs none. So the calls that hand the hub a
binder (`add_service`, `try_unregister_service`,
`register_for_notifications`, `unregister_for_notifications` and
`register_client_callback`, and with the `topic` feature `advertise`,
`withdraw`, `watch` and `unwatch`) do not wait on that process, and a binder
of a stopped process holds none of them up. The registry calls no
publisher, and a stopped watcher cannot hold it up either: a notice it has
no room for fails and is sent again later.

`dump` does not wait on the caller either: the hub writes the dump, or the
reason it is denied, to the caller's fd on a thread of its own and replies
at once, and the dump ends when that thread closes the fd. It writes one
dump at a time. A dump that arrives while one is still being written is
refused with `WOULD_BLOCK`, and the hub's log names the uid and pid of the
caller being written to, at most once a minute. A dump that is refused costs
the hub's thread one lock: the text is made only for the dump that is
written. A write that the reader takes no byte of for 30 seconds is given
up: the hub closes the fd, logs the caller, and writes the next dump. The 30
seconds count time without progress, so a reader that is slow, a pager for
instance, still gets the whole dump. A caller that passes a pipe or a socket
and never reads it therefore holds later dumps off for 30 seconds, not until
the hub restarts.

The hub leaves the blocking mode of the fd alone, as the fd shares its open
file description with the caller: the writer thread waits with `poll` and
then writes at most `PIPE_BUF` bytes. These callers are not bounded by the
30 seconds: one that fills the same pipe from its own copy of the fd between
the `poll` and the `write`, one that passes an fd whose writes it answers
itself (a FUSE file it serves), one that passes a terminal that takes no
output, and, on macOS, one that passes a pipe whose buffer cannot grow to
16 KiB because the system's pipes hold `kern.ipc.maxpipekva`. Each holds
later dumps off until it closes the fd or exits, and nothing else: the
caller is one the policy allows `list`, and every other call is answered.
`rsb dump` passes a pipe it reads itself, so it is none of these.
On macOS the writer sets `F_SETNOSIGPIPE` on the fd, so a write the caller
makes through its own copy of it after the reader is gone fails with
`EPIPE` instead of raising `SIGPIPE`.

## Declaring services

An access rule says who may use a name. A **declaration** says the name is
expected to exist at all — the question `is_declared` answers, and the one a
client uses to tell "not installed" from "not started yet". On Android that
comes from VINTF manifests; on Linux it comes from a `[[service]]` entry in
the same configuration files.

```toml
[[service]]
name = "com.example.IFoo/default"          # pack.age.IFace/instance
start = { systemd = "example-foo.service" }
connection = { ip = "127.0.0.1", port = 8080 }
```

A declaration answers three calls:

| Call | Answered from |
|---|---|
| `is_declared("com.example.IFoo/default")` | the entry existing |
| `get_declared_instances("com.example.IFoo")` | the instance halves of every entry for that interface |
| `get_connection_info("com.example.IFoo/default")` | the `connection` table |

Declared instances are filtered by `find`, so a caller only learns about
instances it could look up.

### Starting a service on demand

With a `start` entry, a `try_get_service` (or `wait_for_interface`) that misses
the service asks for it to be started — AOSP's `tryStartService`, with the
declaration standing in for the init property:

```toml
start = { systemd = "example-foo.service" }
# or
start = { exec = ["/usr/bin/exampled", "--instance", "default"] }
```

`check_service` never does this: it is documented as non-blocking and free
of side effects. Only the `try_get_*` / `wait_*` families start anything (on
Linux; see the Android 15 `r6`+ note above).

The start runs on its own thread and `rsb_hub` does not wait for it — what
tells the client the service is up is the registration notification it is
already waiting on, which is why `wait_for_interface` is the natural call
here. At most one start per name and per activation is outstanding at a
time — names that share one `exec` argv or one `systemd` unit share it, as
init runs one service for several interfaces, and a name whose `start` a
reload changed is not started again while its old start is outstanding — so
a client polling a service that cannot come up does not spawn a copy per
attempt. An `exec` start stays
outstanding for the process's lifetime. `exec` takes an argv list, never a
shell string.

An `exec` program ends with the hub. On Linux and Android the kernel sends it
`SIGTERM` when `rsb_hub` exits, aborts or is killed (`PR_SET_PDEATHSIG`): its
name went with the hub, and a program left running would be started a second
time by the next hub's first lookup. A client's calls on a binder it holds
therefore end too; a service that must outlive the hub is a `systemd` start.
The signal does not reach a process the program forks and leaves behind, a
program that ignores `SIGTERM`, or a set-user-ID, set-group-ID or
file-capability program, for which the kernel clears the setting.

An `exec` program that ends before any name it starts was registered holds
its next start off: 1, 2, 4, 8, 16, then 30 seconds, by the count of such
ends in a row. The hub judges the registration, not the exit code: a program
that exits 0 at once is held off too, a program that could not be run counts
the same, and a lazy service that exits when its clients are gone is started
again by the next lookup. A registration of the name, by any process, ends
the hold-off and the count. A program that registers and then crashes is
therefore started again by each lookup that misses it. The hub's log names
each held-off start at `warn`. `systemd` starts are not held off: the unit's
`StartLimitIntervalSec=` and `StartLimitBurst=` do that. So `exec` is not a
way to run a command on every lookup: a program that registers nothing runs
at most once per hold-off.

> **The configuration is a trust boundary.** A `start` entry runs with
> `rsb_hub`'s privileges, and any client allowed to look the name up can
> trigger it. `rsb_hub` therefore refuses to start if the configuration,
> any file in it, or any directory on the way to them from `/` is writable
> by anyone but its owner, or is owned by someone other than root or
> `rsb_hub` itself — the same check sudo, ssh and cron apply to their own
> configuration. Symlinks are followed, and the directories holding them
> are held to the same rule; every inode is checked through the descriptor
> it is then read from. A world-writable directory such as `/tmp` fails
> even with the sticky bit. Keep it `0644` root-owned in a `0755`
> root-owned directory; for an unprivileged run, under `$XDG_RUNTIME_DIR`
> or `$HOME`.
>
> Every `exec` program (`argv[0]`) is held to the same rule: the program
> and every directory on the way to it from `/`. A program that fails the
> check, or does not exist, fails the load like an untrusted configuration
> file does. On Linux and Android the program needs execute permission
> only; `rsb_hub` does not have to be able to read it. Other OSes have no
> `O_PATH`, so there the check opens the program for reading and the
> program needs read permission as well. The check runs when the configuration is
> loaded and again right before each start: a start whose program fails it
> then is refused and logged, which also covers a program that a failed
> `SIGHUP` reload judged untrusted while the previous policy stays in
> force. The start executes the path after that check, so a replacement
> made between the two is not caught; a path that passed can be replaced
> only by root or by `rsb_hub`'s own uid.

### Reaching an instance through an accessor

An `accessor` entry makes an instance one that clients reach through an
[`IAccessor`](./rpc-transport.md#bridging-rpc-and-the-service-manager-the-accessor-pattern):
the service manager hands a client of the instance the binder registered
under the accessor name, and rsbinder's lookups turn it into a connection to
the socket the accessor serves. It is Android's VINTF `<accessor>` element:

```toml
[[service]]
name = "com.example.IFoo/default"
accessor = "android.os.IAccessor/IFoo/default"
```

The server builds the accessor for the instance and registers it under the
accessor name, which is what an Android server with a VINTF entry does too:

```rust
let accessor = create_accessor("com.example.IFoo/default", provider);
hub::add_service("android.os.IAccessor/IFoo/default", accessor)?;
```

What the declaration changes:

- `try_get_service` / `wait_for_service` / `check_service` of the instance
  (`getService2` / `checkService2` on the wire) answer with the accessor.
  Nothing needs to be registered under the instance name. The hub makes no call on the accessor
  binder, and a binder registered under a name no declaration names as an
  accessor is handed out as the binder it is, whatever its interface. Only a
  client built with rsbinder's `rpc` feature bridges the accessor; without it
  `try_get_service` and `check_service` of the instance return nothing, and
  `wait_for_service` keeps waiting, or, for an instance that is its own
  accessor, returns the accessor binder (below). `rsb` is built without it unless
  `rsbinder-tools`' `rpc` feature is on, so its `check` and `dump` report the
  instance not registered; `rsb check` of the accessor name, when it
  is not the instance name, shows whether the accessor is up.
- A `getService2` / `checkService2` lookup judges `find` on both names, and
  so do the calls Android judges
  that way: `add_service`, `register_client_callback` and
  `try_unregister_service` judge `add`; `register_for_notifications`,
  `unregister_for_notifications`, `is_declared`, `get_declared_instances`,
  `updatableViaApex` and `get_connection_info` judge `find`. A policy grants
  the server `add` on the accessor name and clients `find` on both.
- A `getService2` lookup (not `checkService2`) that misses the accessor
  starts the instance's `start` entry, if it has one: what runs is the
  process that registers the accessor.
- With nothing registered under the accessor name, a lookup finds nothing.
  An rsbinder client then tries the accessors its own process provides
  (`add_accessor_provider`); libbinder does that only when the service
  manager answers without an accessor.
- `register_for_notifications` of an instance whose accessor has another
  name is not told when the accessor registers, as on Android, so
  `wait_for_service` of it finds the accessor by polling, once a second.
- A client that speaks only `getService` (the Android 15 and earlier
  protocols) gets the binder registered under the instance name, which is
  usually none, judged on the instance name alone; its miss still runs the
  instance's `start`.

An instance may name itself as its accessor; the accessor binder is then
registered under the instance name. Then `register_for_notifications` of the
instance is told with the accessor binder itself, and a `wait_for_service`
that the notice wakes returns that binder, not the bridged root, so
`wait_for_interface` of the instance's interface fails with `BadType`;
register the accessor under another name if clients wait for it. Two
instances may not name the same accessor, and the accessor may not be a name `rsb_hub` holds (`manager`, and
with the `topic` feature `rsbinder.topic.registry`): the configuration fails
to load. `--insecure-allow-all` reads no configuration, so under it no
instance has an accessor.

## Linux vs. Android Differences

While rsbinder aims for API compatibility across both platforms, there are
important behavioral differences between the Linux HUB (`rsb_hub`) and
Android's native `servicemanager`:

| Aspect                  | Linux (`rsb_hub`)                       | Android (`servicemanager`)              |
|-------------------------|-----------------------------------------|-----------------------------------------|
| **Process**             | User-space `rsb_hub` binary             | System `servicemanager` daemon          |
| **Access control**      | uid/group policy files ([above](#access-control)) | SELinux MAC policy                      |
| **Service declarations** | `[[service]]` entries ([above](#declaring-services)) | VINTF manifests                        |
| **Accessors**           | `[[service]] accessor` ([above](#reaching-an-instance-through-an-accessor)) | VINTF `<accessor>`  |
| **Service debug info**  | Supported                               | Supported (Android 12+; not on 10/11)   |
| **Binder device**       | Must be created with `rsb_device` (none with `rsb_hub --socket`, see [Without a Binder Driver](./userspace-broker.md)) | Managed by Android init                 |
| **Version selection**   | Always uses Android 16 protocol         | Auto-detected: the SDK version, and on Android 15 a probe |
| **Death notifications** | Supported                               | Supported                               |
| **Diagnostics**         | `rsb`, and `dump` on the HUB itself | `dumpsys` / `service`; `servicemanager` has no `dump` |
| **Readiness**           | `sd_notify(READY=1)` under `Type=notify` | `servicemanager.ready` property         |

On Android, rsbinder automatically detects the SDK version and uses the
appropriate service manager protocol (Android 10 through 17; 17 speaks the
Android 16 protocol, and on Android 15 the numbering is probed, as the SDK
version does not tell it). The per-version
API availability matrix:

| API                                | Android 10 | Android 11 | Android 12+ |
|------------------------------------|:---------:|:---------:|:-----------:|
| `check_service` / `wait_for_service` |     ✓     |     ✓     |      ✓      |
| `add_service`                      |     ✓     |     ✓     |      ✓      |
| `list_services`                    |     ✓     |     ✓     |      ✓      |
| `is_declared`                      |   false   |     ✓     |      ✓      |
| `register_for_notifications`       |     ✗     |     ✓     |      ✓      |
| `unregister_for_notifications`     |     ✗     |     ✓     |      ✓      |
| `get_service_debug_info`           |     ✗     |     ✗     |      ✓      |

Where ✗ means the call returns an error — `StatusCode::UnknownTransaction` from
`get_service_debug_info`, a `Status` with `ExceptionCode::UnsupportedOperation`
from the two notification calls — because the underlying server protocol
predates the API. Android 10 falls back to the legacy C `IServiceManager`,
which only learned the AIDL-based interface in Android 11; `get_service_debug_info`
was added in Android 12. On Linux, rsbinder always uses the Android 16
protocol — what `rsb_hub` implements — so every row in the Android 12+
column applies. `is_declared` answers from the declarations above rather
than from a VINTF manifest, so it is `false` when nothing declares the name,
or when the policy refuses the caller `find` on it or on its declared
accessor; `try_is_declared` tells those apart.

## Using the ServiceManager Object Directly

The convenience functions (`hub::add_service`, `hub::check_service`, etc.) use
a global singleton `ServiceManager` under the hood. If you need more control,
you can obtain the `ServiceManager` instance directly:

```rust
use rsbinder::hub;

// `hub::default()` returns `Result<Arc<ServiceManager>, StatusCode>` — the
// error covers things like an unsupported service-manager protocol.
// Reaching it before `ProcessState::init_default()` is a programming error
// rather than a runtime condition, so that case panics instead, and every
// convenience wrapper in `hub` inherits both behaviors.
let sm = hub::default()?;

// Use methods on the ServiceManager instance
let service = sm.check_service("com.example.myservice");
let services = sm.list_services(hub::DUMP_FLAG_PRIORITY_ALL);
```

This is equivalent to using the free functions but allows you to pass the
service manager as a parameter or store it in a struct.

## Tips

- **`ProcessState::init_default()` comes first.** Every `hub::` function
  panics without it, including the ones whose signature cannot report failure.

- **Wait, do not poll.** A client that starts before its service should call
  `wait_for_interface` / `wait_for_service`, which is event-driven when a
  binder thread pool is running, rather than looping on `check_service`. Use
  `register_for_notifications` when you need every (re-)registration over
  time — it, too, needs the thread pool.

- **Reach for the shell before writing a program.** `rsb list` /
  `info` / `check` / `dump manager` answer most "is it registered, and who
  owns it" questions directly — see
  [Inspecting a running HUB](#inspecting-a-running-hub).
