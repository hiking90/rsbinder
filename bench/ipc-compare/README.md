# ipc-compare

One binary that runs the same workloads over rsbinder, [iceoryx2] and D-Bus
([zbus] on [dbus-broker]), and the scripts that sweep them. It is not part of
the workspace and is not published; it locks the rsbinder crates by path.

[iceoryx2]: https://github.com/eclipse-iceoryx/iceoryx2
[zbus]: https://github.com/dbus2/zbus
[dbus-broker]: https://github.com/bus1/dbus-broker

## Running

`run.sh` needs:

- a binder device (`rsb_device binder`),
- this tree's release service manager, running:
  `cargo build --release -p rsbinder-tools --bin rsb_hub`, then
  `target/release/rsb_hub --config tests/policy/permissive.toml`,
- every CPU on the `performance` governor,
- for the `dbus` sets, `dbus-broker` and systemd's user manager (the script
  starts a bus of its own and stops it),
- a machine doing nothing else. The script records the load average at its
  start and does not refuse a busy machine.

```bash
bench/ipc-compare/run.sh dbus 3     # calls and publish-subscribe, three repeats
bench/ipc-compare/run.sh p3 3       # large payloads, lent and copied
```

`broker.sh` starts and stops its own service managers, so none may be running:

```bash
bench/ipc-compare/broker.sh 3              # callers at once, kernel driver and broker
SET=pubsub bench/ipc-compare/broker.sh 3   # publish-subscribe, kernel driver and broker
```

Each run writes `conditions.txt` and one `results-<repeat>.csv` per repeat
under `plans/` (not tracked). A row is one workload on one implementation:
latency percentiles in nanoseconds, the rate reached, failures, and a note
that says what the row did (what it copied, what it lost).

| Set | Script | What it compares |
| --- | --- | --- |
| `dbus` | `run.sh` | `dbus-calls`, `dbus-large` and `dbus-pubsub` together |
| `dbus-calls` | `run.sh` | Round trips by size, a struct argument, a name lookup, a value read, callers at once |
| `dbus-large` | `run.sh` | Large payloads: in the message, as an fd the receiver maps |
| `dbus-pubsub` | `run.sh` | One publisher to 1, 4 and 8 subscribers, at 1 kHz, 10 kHz and unpaced |
| `p3` | `run.sh` | Large publish-subscribe payloads, read in place and copied out, blocking and polling |
| `load`, `leak` | `run.sh` | Many kernel binder services under many clients, timed and checked for growth |
| (default) | `broker.sh` | Callers at once on the kernel driver and on the user-space broker |
| `SET=pubsub` | `broker.sh` | Publish-subscribe on the kernel driver and on the user-space broker |

The head of `run.sh` lists the remaining sets.

## What the publish-subscribe rows do

rsbinder has three rows where iceoryx2 and D-Bus have one each. The first two
are [rsbinder-topic](../../rsbinder-topic/README.md)'s two ways to carry a
value, which the [book](https://hiking90.github.io/rsbinder/topics.html)
describes in full.

- **Topic ring.** The publisher copies the value into a ring in a sealed
  memfd that every subscriber maps read-only, and each subscriber copies it
  out: two copies of the value, and no call per record. A publish does not
  wait, so the publisher may write over a record while a subscriber reads it;
  the subscriber copies first and then checks that the record was still there.
  There is no reading a ring's record in place.
- **Topic loan.** The publisher borrows a slot of a pool, a second memfd, and
  writes the value there; the ring carries a record that names the slot. A
  subscriber pins the slot while it reads, and the publisher lends no pinned
  slot, so the value can be read where it lies ("in place") or copied out.
- **Oneway calls.** No shared memory: one binder transaction per subscriber
  carries the value. It is what a callback interface does.

**Why two.** The ring takes any value (an AIDL parcelable or bytes) with one
mapping and no slot to pin and give back; at 64 B it is the fastest row of
the table. The cost of its two copies grows with the value and the ring grows
with it, until the ring no longer fits the cache. A loan read in place leaves
the subscriber's copy out, at the price of a pool sized for the largest value
and of bytes as the only kind of value. In these results the loan read in
place is ahead of the ring from 64 KiB, and the loan copied out from 1 MiB;
loans were not measured below 64 KiB.

**Trust.** A subscriber does not trust its publisher by default. The pool is
memory the publisher's process can write, and a publisher that broke the pin
rule could change a slot under a reader. So an "in place" read and a "copy"
of the default subscriber load the bytes with atomic loads into the
subscriber's own memory: a misbehaving publisher can make it read wrong
bytes, and nothing else. A subscriber that can answer for the publisher's
process (its own system's service, not a less privileged process) calls
`unsafe` `Subscriber::trust_publisher`; its samples are then `&[u8]` over the
slot and its copies are plain memory copies. That is the "vouched" number in
the tables, and it changes only the loan's rows: a ring's record is copied
the same way with or without it. iceoryx2's subscriber reads its publisher's
memory as the vouched subscriber does.

## Results

Measured on 2026-12-11 with rsbinder 0.14.0 (`9c96a159`), release builds.

| | |
| --- | --- |
| CPU | AMD Ryzen 7 8845HS, 8 cores / 16 threads, 16 MiB L3 |
| Kernel | Linux 7.3.6, `rust_binder` driver |
| Frequency | `amd-pstate-epp`, governor and EPP `performance`, boost on |
| Pinning | server or publisher on CPU 1; clients or subscribers on CPUs 2–7, 0, 8 |
| Others | iceoryx2 0.10.0, dbus-broker 37, zbus 5.19.0 (blocking API), rustc 1.100.1 |

Every number below is a p50 in microseconds: the median of three repeats.
The one-minute load average was under 0.1 when each set started.

### Round trips, one caller

The caller sends the payload and gets the same bytes back.

| Payload | rsbinder | iceoryx2 | D-Bus |
| --- | ---: | ---: | ---: |
| 8 B | 9.7 | 10.1 | 47.1 |
| 1 KiB | 10.0 | 10.2 | 47.7 |
| 16 KiB | 14.0 | 11.8 | 55.6 |
| 64 KiB | 66.9 | 16.7 | 68.4 |
| 1 MiB | 907 (323) | 77.9 | 382 |
| 4 MiB | 2535 (1344) | 190 | 3594 |
| 16 MiB | 14893 (9855) | 4428 | 18530 |
| 64 MiB | 46989 (41222) | 15761 | 113967 |

Past 16 KiB rsbinder's row is `Parcel::write_blob`, which puts the payload in
a new memfd for each direction. A round trip of that row copies the payload
five times and allocates three `Vec`s of its size; iceoryx2's copies it twice
into memory mapped once. The number in parentheses is the same call with each
side reading into a `Vec` it keeps (`Blob::read_into`).

A memfd made once and passed as a file descriptor, which the server maps,
costs the same at every size:

| Payload | rsbinder (`ParcelFileDescriptor`) | D-Bus (`h`) |
| --- | ---: | ---: |
| 64 KiB | 18.0 | 57.8 |
| 1 MiB | 20.0 | 59.6 |
| 64 MiB | 21.3 | 62.2 |

### Other calls

| Call | rsbinder | iceoryx2 | D-Bus |
| --- | ---: | ---: | ---: |
| A struct of 8 fields as the argument | 11.0 | 10.2 | 53.2 |
| A name looked up, to an object that can be called | 11.8 | 312 | 28.1 |
| A value read by a call | 9.5 | — | 48.9 |
| A value read from local state | < 0.1 (state topic) | < 0.1 (blackboard) | 0.1 (property cache) |

### Callers at once

64-byte round trips to one server whose threads are on one CPU.

| Callers | rsbinder | iceoryx2 | D-Bus |
| ---: | ---: | ---: | ---: |
| 1 | 9.6 | 10.2 | 47.2 |
| 2 | 10.1 | 10.0 | 54.0 |
| 4 | 20.7 | 9.7 | 59.0 |
| 8 | 42.9 | 7.3 | 85.6 |
| 16 | 89.9 | 12.0 | 156 |

With the server's threads left to the scheduler rsbinder takes 11.1, 16.2 and
41.4 at 4, 8 and 16 callers. In some repeats iceoryx2 at 4 callers and more
completed fewer calls than were sent; the row's note has the count.

### Publish-subscribe at 10 kHz

One publisher, subscribers that block. "In place" reads a stamp at the head of
the payload where it lies; "copy" copies the whole payload out first.

| Payload, subscribers | Topic ring (copy) | Topic loan (copy) | Topic loan (in place) | Oneway calls | iceoryx2 (in place) | D-Bus signal |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 64 B, 1 | 4.0 | — | — | 6.4 | 7.3 | 30.1 |
| 64 B, 8 | 5.1 | — | — | 14.5 | 12.5 | 36.5 |
| 64 KiB, 1 | 8.5 | 13.8 | 5.6 | 13.0 | 8.5 | 45.0 |
| 64 KiB, 8 | 13.0 | 16.2 | 6.7 | 33.9 | 13.4 | 77.3 |
| 1 MiB, 1 | 115 | 51.9 | 21.0 | fails | 25.4 | 260 |
| 1 MiB, 8 | 279 | 122.7 | 22.9 | fails | 30.5 | 1511 |

- The loan read in place is from the `p3` set, the other columns from
  `dbus-pubsub` of the same night; `dbus-pubsub` has that row since.
- A oneway call carries its payload in the transaction, whose buffer ends
  below 1 MiB.
- D-Bus does not hold 10 kHz at 1 MiB: 6155 msg/s to one subscriber, 1053 to
  eight.
- The topic ring does not hold it at 1 MiB to eight subscribers (5779 msg/s,
  records lost in every repeat). The loan copied out is at its limit there: it
  held 10 kHz in these repeats and lost records in some repeats of other runs.
  The loan read in place held it in every run.

### Large payloads, read the same way

10 kHz, subscribers that block. "vouched" is a subscriber that called
`Subscriber::trust_publisher`, which copies a lent value as `memcpy` does.

| Payload, subscribers | Read | rsbinder loan | iceoryx2 |
| --- | --- | ---: | ---: |
| 64 KiB, 1 | in place | 5.6 | 8.5 |
| 64 KiB, 1 | copy | 13.8 (vouched 13.0) | 16.1 |
| 1 MiB, 1 | in place | 21.0 | 25.4 |
| 1 MiB, 1 | copy | 51.7 (vouched 37.2) | 68.1 |
| 1 MiB, 8 | in place | 22.9 | 30.8 |
| 1 MiB, 8 | copy | 122.7 (vouched 114.6) | 121.0 |
| 4 MiB, 1 | in place | 114.6 | 80.5 |
| 4 MiB, 1 | copy | 2834 (vouched 1014) | 354 |
| 4 MiB, 8 | in place | 113.7 | 86.6 |
| 4 MiB, 8 | copy | 6320 | 6324 |

At 4 MiB rsbinder's publisher does not reach 10 kHz even when the subscribers
read in place (8801 msg/s to one subscriber against iceoryx2's 10196), and
neither side reaches it when they copy. The next section has the reason.

Subscribers that poll keep the order: at 1 MiB to one subscriber, 17.0 against
17.7 in place and 49.0 (vouched 33.9) against 63.8 copied.

### Why the 4 MiB loan is the slower one

Measured on 2026-12-12 on the same machine and build, by single rows
(`ipc-compare b3 ...`; the head of `src/main.rs` has the arguments), three
repeats each, the one-minute load average under 0.5.

The time is in the publisher's copy into the slot, and what decides it is how
many slots the publisher goes round. With `b3 --stages yes` each side reports
its spans: at 4 MiB to one subscriber reading in place at 10 kHz, rsbinder's
publisher takes 109.1 µs (p50) to write a value and goes round three slots,
iceoryx2's 71.7 µs and two. Lending the slot, publishing it and waking the
subscriber are each under 10 µs on both sides.

The copy alone, one thread writing 4 MiB into K places of one mapping in turn
(`ipc-compare places --size 4194304 --k K`), takes 72 µs with two places, 90
with three and 128 with four: three slots and the buffer copied from are
16 MiB, this CPU's L3. A pool in huge pages (`b3 --huge yes`,
`PublisherBuilder::lend_huge_pages`) brings the row to one subscriber from
113.7 to 97.5 that day, and the publisher to 10 kHz.

rsbinder-topic's pool goes round three slots here by its rule for which slot
to lend. Of the slots every subscriber has read past it lends the one published
second last, not the last: the last is the one the subscribers just read, their
cores still hold its lines, and a write has to take them back first. A
subscriber that follows the publisher leaves two slots in turn. One that has
not yet read the newest value, as here, where a 4 MiB write takes longer than
the 100 µs between two of them, leaves three. iceoryx2's publisher went round
two.

The rule is a trade, and the value's size against the cache decides which side
of it a topic is on. A build changed to lend the slot read last instead (it is
not in the tree), to one subscriber:

| Row | The pool's rule | The slot read last | iceoryx2 |
| --- | ---: | ---: | ---: |
| 1 MiB, vouched copy, 10 kHz | 38.0 | 72.6 | 72.3 |
| 2 MiB, vouched copy, 10 kHz | 70.4 | 97.4 | 97.0 |
| 4 MiB, vouched copy, 1 kHz | 282.6 | 235.3 | 249.9 |
| 4 MiB, in place, 10 kHz | 116.0 | 81.5 | 81.0 |

Unpaced, the pool's rule carries 10 to 60 % more values a second from 256 KiB
to 2 MiB when the subscriber copies each out, and a third fewer at 4 MiB read
in place. To eight subscribers the 2 MiB rows are already on the 4 MiB side.
These sizes are this CPU's: 1 MiB of L2 a core and 16 MiB of L3.

**A pool deeper than the cache.** A publisher that outruns its subscriber
fills the pool as deep as it was made, and writes and reads then go round all
of it. These rows give a 1 MiB pool 19 slots (19 MiB): unpaced with
backpressure, a subscriber that copies without vouching carries 13600 msg/s.
With `--keep 2` (5 slots), or with `--window 2`, which holds the publisher two
values ahead, it carries 37000.

### On the user-space broker

The same binaries, first on the kernel driver, then on `rsb_hub --socket` in a
namespace without a binder device. The broker has one I/O thread. 10 kHz.

| Payload, subscribers | Row | Kernel driver | Broker |
| --- | --- | ---: | ---: |
| 64 B, 1 | topic ring, block | 4.0 | 4.0 |
| 64 B, 1 | topic ring, poll | 0.3 | 0.3 |
| 64 B, 8 | topic ring, block | 5.1 | 5.1 |
| 64 KiB, 1 | topic ring, block | 8.6 | 8.5 |
| 64 KiB, 1 | loan, in place | 5.6 | 5.6 |
| 64 KiB, 8 | loan, in place | 6.8 | 6.8 |
| 1 MiB, 1 | topic ring, block | 116.4 | 116.8 |
| 1 MiB, 1 | loan, in place | 21.0 | 21.0 |
| 1 MiB, 1 | loan, copy | 52.0 | 52.5 |
| 1 MiB, 8 | loan, in place | 22.8 | 23.6 |
| 1 MiB, 8 | loan, copy | 122.8 | 123.6 |
| 64 B, 1 | oneway calls | 6.4 | 11.2 |
| 64 B, 8 | oneway calls | 13.8 | 44.3 |
| 64 KiB, 1 | oneway calls | 13.4 | 24.7 |
| 64 KiB, 8 | oneway calls | 34.1 | 114.3 |

A topic's records go through shared memory and its waits through a futex: the
broker hands the memory over once and is not in the path of a record. A oneway
call goes through the broker's socket each time, and at 64 KiB to eight
subscribers the one broker thread carries 5441 msg/s of the 10000 asked.

## Reading the numbers

- **One machine.** Every number is from the x86-64 laptop CPU above. Nothing
  here was measured on aarch64 or on Android. Where a loan's rows turn from
  ahead of iceoryx2 to behind it (between 2 and 4 MiB here) follows the sizes
  of this CPU's caches.
- **p50, three repeats.** The CSVs have p99, p99.9 and the maximum; the tables
  do not.
- **What a row copies decides the large rows.** A row that copies 1 MiB out
  costs 30 µs and more for the copy alone, so set a row against the one that
  reads the same way. iceoryx2's subscriber in `dbus-pubsub` reads in place.
- **The ring and the loan.** rsbinder-topic's ring copies a record in and out
  and does not trust its publisher; its ring for 1 MiB records (17.8 MB) is
  larger than this CPU's L3. For payloads of 64 KiB and more the loan is the
  row to use.
- **Unpaced rows.** `dbus-pubsub` also publishes as fast as it can. Through
  dbus-broker, which has no flow control for signals, those rows vary by
  orders of magnitude between repeats; none are in the tables.
- **A busy machine changes the publish-subscribe rows first.** A run with
  other work on the machine kept the round-trip rows and moved the 1 MiB
  publish-subscribe rows by a factor of ten and more between repeats.
