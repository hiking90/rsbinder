# rsbinder-tools

[![crates.io](https://img.shields.io/crates/v/rsbinder-tools.svg)](https://crates.io/crates/rsbinder-tools)
[![GitHub](https://img.shields.io/badge/github-hiking90%2Frsbinder-8da0cb?logo=github)](https://github.com/hiking90/rsbinder/tree/master/rsbinder-tools)

This crate provides essential CLI tools for using Binder IPC on Linux systems. While Android has several built-in tools for binder IPC, Linux environments require additional utilities to set up and manage Binder IPC infrastructure.

## Installation

### From crates.io
```bash
$ cargo install rsbinder-tools
```

The feature `topic`, off by default, adds `rsb_hub`'s registry of topic names
and `rsb topics`:
```bash
$ cargo install rsbinder-tools --features topic
```

The feature `broker`, off by default and experimental, lets `rsb_hub` serve
without a binder device: `rsb_hub --socket` runs a user-space broker on a Unix
socket (`/var/run/rsbinder/broker` unless a path is given), and processes
built with rsbinder's `broker` feature reach it with `ProcessState::init` on
that path, or with `init_default` on a machine that has no binder device.
`--socket-mode`, `--socket-owner` and `--socket-group` decide who may connect
(default `0600`), and `--socket-threads` how many threads read and write the
broker's sockets (default 1). Android's libbinder cannot connect to it. The
broker is the crate [`rsbinder-broker`](https://crates.io/crates/rsbinder-broker).

### From source
```bash
$ git clone https://github.com/hiking90/rsbinder.git
$ cd rsbinder
$ cargo build --release
```

## The tools

| Tool | Kind | Runs |
| --- | --- | --- |
| [`rsb_device`](#rsb_device) | command, as root | once per device, before anything opens it |
| [`rsb_hub`](#rsb_hub) | daemon | for as long as the device serves binder, one per device |
| [`rsb`](#rsb) | command | whenever you want to ask the running `rsb_hub` something |

`rsb device ARGS` and `rsb hub ARGS` run `rsb_device ARGS` and `rsb_hub ARGS`:
`rsb` replaces itself with the program installed beside it, or else found on
`PATH`, so the pid, the signals and the exit status are that program's. The
word comes first, its options after it.

The two commands report their own errors on stderr as `<tool>: <message>`
and print the log of the rsbinder library only when `RUST_LOG` asks for it.
The daemon writes what it reports through its log, filtered by `RUST_LOG`
(default `warn`): on a terminal with a timestamp, and under systemd in the
form the journal reads a priority from, so `journalctl -p err` finds its
errors. A failure to start that `RUST_LOG` filters out is written as plain
text instead, as are clap's command-line errors and a panic message.

## rsb_device

A utility for initializing the Linux binder environment and creating binder device files.

### Usage
```bash
$ sudo rsb_device <device_name> [--owner <USER>] [--group <GROUP>] [--mode <MODE>]
```

### Example
```bash
# Root-only device (the default)
$ sudo rsb_device binder

# Grant a group access -- the /dev/kvm model
$ sudo groupadd -f binder
$ sudo usermod -aG binder "$USER"
$ sudo rsb_device binder --group binder --mode 0660

# A device of one user's own (mode 0600); a digits-only USER is a uid
$ sudo rsb_device binder-alice --owner alice
$ sudo rsb_device binder-1000 --owner 1000

# Remove it; a new device of the same name lets any uid's service manager register
$ sudo rm /dev/binderfs/binder-alice
```

### What it does
**rsb_device** uses the kernel's binderfs feature to create new binder device files and requires root privileges. It performs the following operations:

1. **Directory Creation**: Creates `/dev/binderfs` directory if it doesn't exist
2. **Filesystem Mount**: Executes `mount -t binder binder /dev/binderfs` to mount binderfs
3. **Device Creation**: Uses kernel ioctl interface to create `/dev/binderfs/<device_name>`
4. **Ownership and permissions**: Applies `--owner` and `--group` (each unchanged by default) and `--mode` (default `0600`); when the ids change, the mode is first narrowed to what the old and the new mode both grant
5. **Symlink**: Links `/dev/<device_name>` to `/dev/binderfs/<device_name>`; if `/dev/<device_name>` already exists as anything else, it is left unchanged and a warning is printed

### Why the device is root-only by default
Binder has no in-kernel access control of its own, so the device node is the
only thing deciding who may speak binder at all -- exactly like `/dev/kvm`
being `0660 root:kvm`. `rsb_device` therefore creates it root-only and makes
you widen it deliberately. `rsb_hub` layers per-service policy on top of this;
the two are independent gates.

### Output
After successful execution, the binder device will be accessible at `/dev/binderfs/<device_name>` and ready for IPC operations.

For detailed technical information, refer to the [Linux kernel binderfs documentation][kernel_binder_doc].

[kernel_binder_doc]: https://www.kernel.org/doc/html/latest/admin-guide/binderfs.html#mounting-binderfs

## rsb_hub

The service manager for Linux — the counterpart of Android's `servicemanager`.

### Usage
```bash
# With an access-control policy (a file, or a directory of *.toml files,
# names starting with "." ignored; defaults to /etc/rsbinder/hub.d)
$ rsb_hub --config /etc/rsbinder/hub.d

# With no access control at all -- development and test only
$ rsb_hub --insecure-allow-all
```

`rsb_hub` denies every request its policy does not allow, and refuses to start
when it cannot load one. The configuration and every directory above it, up to
`/`, must be writable by nobody but their owner (root or the uid `rsb_hub` runs
as), and so must every `exec` program it names and the directories above that
program; a configuration or program under `/tmp` is refused. For an
unprivileged run put them under `$XDG_RUNTIME_DIR` or `$HOME`. The program is
checked at load and again right before each start, which is refused and logged
if the program fails it then. `SIGHUP` reloads the policy in place; a
reload that fails keeps the policy already in force, and `rsb dump
manager` says so (`last reload: FAILED`); `rsb_hub --check-config` judges the
files beforehand and exits 1 if they do not load. A reload judges requests
made after it: a `registerForNotifications` callback registered before it keeps
receiving the name's binder, because `find` is checked when the callback is
registered, as in AOSP `servicemanager`. Restart `rsb_hub` or the client to
revoke one. See the
[Service Manager chapter](https://hiking90.github.io/rsbinder/service-manager.html#access-control)
for the file format.

`SIGTERM` (and `SIGINT`) stop it cleanly, exiting 0 rather than dying by
signal. Under systemd use `Type=notify`: `rsb_hub` reports `READY=1` only once
it holds handle 0, so units ordered `After=` it never race the registry.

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

A binder device has exactly one service manager. Starting a second `rsb_hub`
on the same device exits 1 and says so; give it its own device
(`sudo rsb_device other --group binder --mode 0660 && rsb_hub --device other`)
to run an independent one.

### Features

- **Service Registration / Discovery**: services register under a unique name; clients look them up by it
- **Lifecycle Management**: dead services are reaped, and death notifications delivered
- **Access Control**: per-name `add` / `find` policy plus a global `list` gate (`[global] list`), keyed on caller uid and group, default-deny, reloadable with `SIGHUP`
- **Service Declarations**: `[[service]]` entries answer `isDeclared` / `getDeclaredInstances` / `getConnectionInfo`, the Linux stand-in for VINTF manifests; an `accessor` key hands clients of the instance the `IAccessor` registered under that name, as VINTF `<accessor>` does
- **On-Demand Start**: a `getService` that misses a declared service starts it (`checkService`, and so `rsb check`, never does), via systemd or a configured command; an `exec` command's program (`argv[0]`) runs with `rsb_hub`'s privileges, so it must be an absolute path and pass the configuration's own ownership and mode check when the configuration is loaded and again right before each start
- **Topic names** (feature `topic`): a registry of topic names under `[[topic]]` rules
- **Notification System**: callbacks for service availability changes
- **Dump Priorities**: `listServices` filters by the AOSP `DUMP_FLAG_PRIORITY_*` flags — a listing filter, not an access-control mechanism

### API Compatibility
**rsb_hub** implements the same interface as Android's service manager, ensuring compatibility with existing binder applications. It supports:

- `addService()`: Register a new service
- `getService()`: Retrieve a service by name
- `listServices()`: List all registered services
- `checkService()`: Check if a service exists
- `registerForNotifications()`: Register for service lifecycle notifications

### Implementation Details

Access control is keyed on the credential the kernel vouches for — the caller
uid the binder driver fills in itself — with groups resolved through NSS. That
is what makes the policy portable to any Linux without requiring SELinux.
Deliberately unused: **pid**, because pid reuse makes every pid-derived
attribute unsound as an authorization key.

## rsb

Ask the running service manager what it knows -- the Linux counterpart of
Android's `service` and `dumpsys -l`.

### Usage
```bash
$ rsb list                                  # what is registered
$ rsb info                                  # ... and which pid owns each
$ rsb check com.example.IFoo/default        # is it up yet?
$ rsb declared com.example.IFoo/default     # is it even configured?
$ rsb instances com.example.IFoo            # every declared instance
$ rsb connection com.example.IFoo/default   # declared ip:port, if any
$ rsb access 1000 find com.example.IFoo/default  # may uid 1000 look it up?
$ rsb dump manager                          # rsb_hub's own registry
$ rsb dump manager com.example              # ... narrowed by substring
$ rsb cmd com.example.IFoo/default status   # a service's own command line
$ rsb topics                                # topic names (feature topic)
```

Every command takes `-d, --device <NAME>` (default `binder`) to ask the
`rsb_hub` of another device.

Exit status is the answer: `0` yes, `1` no (not registered, not declared), `2`
the question could not be answered -- no service manager, or its policy denied
it. So `rsb check foo || start-foo` reads the way it looks.

`rsb` is an ordinary binder client, so `rsb_hub`'s policy applies to it
like anything else: `list` and `info` need `list`, and every name they report
is filtered by `find`; `dump <name>` needs `find` on `<name>`, and for `manager`
also `list`. A denial is reported as a denial rather than as an empty result --
except for `check` and the lookup `dump` starts with, where the hub answers a
denied `find` exactly as it answers an unregistered name, by design, so that a
denied caller cannot use it to enumerate which names exist.

`dump <name>` works on any service, not just the hub: it sends
`DUMP_TRANSACTION` and prints whatever the service writes, which for an
rsbinder service is its `Interface::dump` implementation.

`cmd <name> <args>...` is Android's `cmd`: the service runs the command line in
its own process (`Interface::shell_command`) on this terminal's stdin, stdout
and stderr. Everything after `<name>` is the service's. Its exit status is the
handler's, 0 to 254; 255, with a line on stderr, means the command could not be
run or did not end with such a status, so a `cmd` that was parsed does not use
the `1` and `2` above. A command line `rsb` itself refuses (no
`<name>`, an unknown option before `cmd`) still exits `2`, the same as a handler
returning 2; after `cmd`, a word that is not an option `cmd` takes is `<name>`
even when it starts with `-`, a mistyped option included. A service runs a command for root and for its own uid. A file the
handler asks for is opened by `rsb` for a service of the same uid, and
for another uid only with `--allow-open` before `<name>`.

Part of [rsbinder](https://github.com/hiking90/rsbinder). Apache-2.0.
