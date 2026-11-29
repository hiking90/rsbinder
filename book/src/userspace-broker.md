# Without a Binder Driver (broker)

**Experimental.** Kernel binder needs a kernel that has it. On a system that
has no binder driver, FreeBSD for one, the `broker` feature puts a user-space
process in the driver's place: every process connects to it over a Unix
socket, and it does between them what the driver does. It routes calls and
replies, hands out handles and counts the references on them, tells of deaths,
passes file descriptors, and asks a process for more threads.

Everything above the driver is the code that runs on kernel binder: proxies,
native services, `Parcel`, AIDL, death recipients, the thread pool, the service
manager. A service written for kernel binder runs on a broker unchanged.

This is rsbinder's own path. Android's `libbinder` cannot connect to a broker,
and a broker cannot talk to a kernel binder device. Between two machines, or
between a guest and its host, use the [RPC transport](./rpc-transport.md).

The feature sits in the Experimental
[stability tier](./stability-tiers.md): the frames a process and the broker
exchange may change in any release, and both ends have to be built from the
same one.

## Running it

The broker runs inside the service manager. Build `rsbinder-tools` with its
`broker` feature and start `rsb_hub` with `--socket`:

```bash
$ cargo build -p rsbinder-tools --features broker
$ sudo install -d -o "$USER" /var/run/rsbinder
$ rsb_hub --socket --socket-mode 0660 --socket-group binder
```

`--socket` alone listens on `/var/run/rsbinder/broker`; `--socket=PATH` names
another path. The value needs the `=`.

The socket's mode and owner are what a device node's are on kernel binder: a
process that cannot connect to the socket cannot speak binder to this hub.

| Option | Meaning | Default |
|---|---|---|
| `--socket-mode MODE` | octal permission bits of the socket | `0600`, the owner only |
| `--socket-owner USER` | user name or uid to own it | unchanged |
| `--socket-group GROUP` | group name or gid to own it | unchanged |
| `--socket-threads N` | threads that read and write the broker's sockets | `1` |

The hub's own access control is the same as on a device: the broker reads each
peer's uid and pid from its socket, and the hub's policy is checked against
them. See [Service Manager](./service-manager.md).

`rsb_service --socket` (or `--socket=PATH`) inspects a hub that runs this way.

## Connecting a process

Enable the feature in the process too:

```toml
[dependencies]
rsbinder = { version = "0.14", features = ["broker"] }
```

`ProcessState::init_default()` then chooses by what the machine has:

| The machine has | `init_default()` opens |
|---|---|
| a binder device (`/dev/binderfs/binder` or `/dev/binder`) | the device, also when this process may not open it: that is an error, not a reason to look elsewhere |
| no device, on a system that can have one (Linux, Android) | the socket `/var/run/rsbinder/broker` if it exists, else the device path, so the error names the device |
| no device, on any other system | the socket `/var/run/rsbinder/broker` |

`ProcessState::init(path, max_threads)` takes either: a path that is a socket
is a broker's, anything else is a device. The library reads no environment
variable for this.

A process that starts before the hub finds no socket and fails to initialize,
as it does when a device is missing.

## What differs from kernel binder

- **The hub and the broker are one process.** When `rsb_hub` ends, every
  connection ends with it: calls return `DeadObject` and
  `join_thread_pool` returns an error. Restart the services with the hub, as
  an init system does. A handle does not outlive the hub, where on a device it
  outlives a restarted service manager.
- **A call crosses two sockets** instead of one `ioctl`. On one machine a
  64-byte call and its reply took 17 µs against 10 µs on the driver, with no
  other connection or with two thousand idle ones beside it. With one I/O
  thread, the default, every call passes through that thread, and callers at
  once shared about 150,000 calls a second between them, however many they
  were. With eight callers `--socket-threads 2` raised that to about 240,000
  and `4` to about 260,000, at more CPU time a call; the driver did 480,000
  there. One caller gains nothing from more threads, and eight threads did
  less than four on that machine of sixteen CPUs.
- **These are not there**, and `TransportCaps` says so by leaving
  `KERNEL_KNOBS` out: freezing and freeze notifications, extended errors, the
  oneway spam report, SELinux contexts, and scheduler priority inheritance.
- **The receive limit is counted, not mapped.** A process still receives at
  most the size it asked for (1 MB less two pages by default), and half of it
  for oneway calls, but there is no mapping: the bytes of a call are copied
  through the sockets.
- **A process that does not read is cut off** once about 4 MB of frames wait
  for it, where the driver would fail the calls and leave the process be.
- **A delivery whose file descriptors the receiver has no numbers for fails
  alone, as on the driver.** The system drops the descriptors (FreeBSD's
  `recvmsg` fails with `EMFILE`, Linux truncates them). A lost reply fails its
  call with `FailedTransaction`; a lost call's caller gets `FailedTransaction`
  too, and a lost oneway call is dropped. The parcel is returned at once, so
  the next oneway call for the same object comes, and the thread that could
  not take it goes on reading. The same holds where the hub's process is the
  one short of numbers: the frame it could not take fails its sender with
  `FailedTransaction`, and the connection stays. On macOS a thread still
  loses its connection on such a delivery: the call fails with `Errno(-24)`
  (`EMFILE`) and the thread's next call connects anew.
- **FreeBSD 15.0 and 15.1 need the fix of FreeBSD-SA-26:57.unix**
  (15.1-RELEASE-p3, 15.0-RELEASE-p13 or later). Without it a `recvmsg` that
  cannot install a descriptor, with more bytes waiting behind it, never
  returns: the thread spins in the kernel and cannot be killed.
- **The hub logs why the broker closed a connection**, at `warn` (the hub's
  default), when the reason is not that the process or thread ended: a read
  or write that failed, descriptors lost, a frame it could not read, a frame
  the protocol does not allow, more than about 4 MB waiting. A process or
  thread that ended is logged at `debug`.

A [stream](./streaming.md)'s shared-memory ring, FMQ (`rsbinder::fmq`),
[shared memory](./shared-memory.md) and [topics](./topics.md) work on a broker
as on the driver: the
broker passes the memory's file descriptor, and what goes through the memory
afterwards does not pass the broker. That holds on Linux, Android and FreeBSD.
FreeBSD differs from Linux in how a peer is kept from writing memory it may
only read, and in how a topic's subscriber is woken:

| | Linux and Android | FreeBSD |
|---|---|---|
| Memory a peer may only read | `F_SEAL_FUTURE_WRITE`, a seal on the file | the fd's capsicum rights: reading, mapping for reading, `fstat`, `fcntl`; no right can be given back |
| A topic subscriber's wait | a futex on the topic's memory ([`Wake::Futex`](./topics.md)), or a socket | always a socket: FreeBSD has no futex wait on a read-only mapping, so `Wake::Futex` is served as `Wake::Fd` |
| A wake that names some waiters (`EventFlag` bits) | only those wake | every waiter on the word wakes, looks again and sleeps again |
| What a received memfd is checked for | seals, a tmpfs file, every page present | seals and size: FreeBSD answers neither `fstatfs` nor `SEEK_HOLE` for a memfd |

A FreeBSD kernel built without `options CAPABILITIES` cannot make memory
read-only for a peer, and a topic or a read-only heap is refused there
(`Unsupported`).

## Looking inside

A kernel binder device has the `stats` and `state` files of binderfs. On a
broker the same question goes to the hub: its dump ends with what the broker
holds.

```bash
$ rsb_service --socket dump manager
...
broker: 4 processes, 7 threads, 3 nodes, 1 calls not yet delivered or answered, 2 death requests
  pid 771655 uid 0 manager: threads 1 (loopers 1, waiting 0, in a call 1), asked to start 0/0, handles 1, own nodes 2, receiving 40/1040384 bytes (oneway 0), parcels held 1, queued 0, deaths not acknowledged 0
  pid 771661 uid 0: threads 2 (loopers 2, waiting 2, in a call 0), asked to start 0/15, handles 1, own nodes 1, receiving 0/1040384 bytes (oneway 0), parcels held 0, queued 0, deaths not acknowledged 0
```

One line a process: its threads and how many of them wait for work, the
handles it holds and the objects it has given out, how much of its receive
limit is in use, the parcels it was given and has not returned, and what waits
for a thread of it. A process whose `queued` grows while no thread of it is
`waiting` is not reading. The call that asks is itself in the count.

Only the context manager may read it (`ProcessState::broker_state`), and the
hub shows it to a caller its policy lets `list`. The wording is for a person
and changes without notice.

## Where it has run

| System | What ran |
|---|---|
| Linux | The test suites that need a binder driver, in a namespace where no device is visible: the AIDL test service in both its forms, death notifications, lazy services, streams, FMQ, topics and the topic fleet's faults, and the RPC gateways |
| FreeBSD 15.1 | The same, shared memory included, but the freeze tests (they read binderfs's feature files), with the hub's policy in force |

`scripts/run_broker_suite.sh` is that run.
