# rsbinder-broker

[![crates.io](https://img.shields.io/crates/v/rsbinder-broker.svg)](https://crates.io/crates/rsbinder-broker)
[![Docs.rs](https://docs.rs/rsbinder-broker/badge.svg)](https://docs.rs/rsbinder-broker)

**Experimental.** A user-space stand-in for the binder driver, for
systems that have none (FreeBSD first). An rsbinder process connects to the
broker over a Unix stream socket and sends it the commands it would write to
`/dev/binder`; the broker does what the driver does between processes:
translates handles, records the caller, counts references, reports deaths and
routes each transaction to a thread of its target.

This path is rsbinder's own. Android's libbinder speaks to the kernel driver
and cannot connect to the broker; `Parcel` contents and AIDL are the same on
both.

The frames may change in any release. A release that changes them raises
`wire::VERSION`, and the broker refuses a process that speaks another one, so
build the broker (`rsb_hub`) and the processes that connect to it from one
release. The crate's version is its own, not `rsbinder`'s; see the
[stability tiers](https://hiking90.github.io/rsbinder/stability-tiers.html).

What is here:

- `wire`: the frames the two sides exchange, and their codec.
- `socket`: frames and their file descriptors on a Unix stream socket.
- `broker` (feature `broker`): the state that routes them, with no I/O in it:
  which thread a call goes to, a call back into a waiting thread, what a
  caller is told when the other end is gone; the objects a parcel carries:
  handles, the counts on them, and what an object's owner is told as
  references come and go; oneway calls, one at a time for an object; the
  bytes a process receives at a time; death notifications; the request for
  more threads; and file descriptors, which it passes on with the parcel
  that lists them.
- `server` (feature `broker`): that state on its sockets, on one I/O thread
  or more, each waiting with `epoll`, `kqueue` or `poll(2)` as the system
  has.

`rsb_hub --socket` (rsbinder-tools feature `broker`) runs it beside the
service manager, and rsbinder's feature `broker` is the process's side.
