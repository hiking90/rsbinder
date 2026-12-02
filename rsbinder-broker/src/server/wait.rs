// Copyright 2026 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! What an I/O thread sleeps on: its connections, the socket it is woken
//! through, and the listening socket.
//!
//! A thread of a process that speaks binder is a connection here, so a
//! system has hundreds of them and nearly all are idle at any moment. With
//! `poll` every one of them is handed to the system at every wait: a call's
//! round trip grew by a fifth of a microsecond for each idle connection, to
//! fourteen times its length with a thousand. So the set is kept by the
//! system where it can be ([`Waiter`] is `epoll` on Linux and Android,
//! `kqueue` on the BSDs and Apple's systems) and a wait costs what is ready.
//! Elsewhere it is `poll` over a list kept here.
//!
//! All three report by level: a descriptor that is still readable when the
//! next wait starts is reported again. The server reads a connection once a
//! turn and relies on that.

use std::io;
use std::os::fd::BorrowedFd;
use std::time::Duration;

/// A descriptor that is ready, by the number it was added under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Ready {
    pub(super) token: usize,
    /// There is something to read, or the peer is gone, or it failed: a read tells which.
    pub(super) readable: bool,
    /// It was asked for and there is room to write.
    pub(super) writable: bool,
}

/// A set of descriptors, and the wait for one of them to be ready.
pub(super) trait Wait: Sized {
    fn new() -> io::Result<Self>;

    /// Waits on `fd` to be readable from here on, reported as `token`.
    fn add(&mut self, fd: BorrowedFd<'_>, token: usize) -> io::Result<()>;

    /// Waits on `fd` to be writable too, or no longer.
    fn writable(&mut self, fd: BorrowedFd<'_>, token: usize, on: bool) -> io::Result<()>;

    /// Waits on `fd` no more; `writable` is whether it was last asked to be.
    fn remove(&mut self, fd: BorrowedFd<'_>, token: usize, writable: bool) -> io::Result<()>;

    /// Waits up to `timeout`, or without limit, and adds what is ready to `ready`.
    fn wait(&mut self, timeout: Option<Duration>, ready: &mut Vec<Ready>) -> io::Result<()>;
}

#[cfg(any(target_os = "linux", target_os = "android"))]
pub(super) type Waiter = epoll::Epoll;
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "openbsd",
    target_os = "netbsd"
))]
pub(super) type Waiter = kqueue::Kqueue;
#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "openbsd",
    target_os = "netbsd"
)))]
pub(super) type Waiter = polled::Polled;

#[cfg(any(
    test,
    not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "openbsd",
        target_os = "netbsd"
    ))
))]
fn timespec(limit: Duration) -> rustix::event::Timespec {
    rustix::event::Timespec {
        tv_sec: i64::try_from(limit.as_secs()).unwrap_or(i64::MAX),
        tv_nsec: limit.subsec_nanos().into(),
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
mod epoll {
    use super::{timespec, Ready, Wait};
    use rustix::event::epoll::{self, CreateFlags, Event, EventData, EventFlags};
    use rustix::io::Errno;
    use std::io;
    use std::mem::MaybeUninit;
    use std::os::fd::{BorrowedFd, OwnedFd};
    use std::time::Duration;

    /// The events one wait takes: more that are ready come with the next.
    const BATCH: usize = 64;

    pub(in super::super) struct Epoll {
        set: OwnedFd,
    }

    #[cfg(test)]
    impl Epoll {
        /// The set's own descriptor, which epoll refuses to wait on.
        pub(in super::super) fn set(&self) -> BorrowedFd<'_> {
            std::os::fd::AsFd::as_fd(&self.set)
        }
    }

    impl Wait for Epoll {
        fn new() -> io::Result<Self> {
            let set = epoll::create(CreateFlags::CLOEXEC)?;
            Ok(Epoll { set })
        }

        fn add(&mut self, fd: BorrowedFd<'_>, token: usize) -> io::Result<()> {
            let data = EventData::new_u64(token as u64);
            Ok(epoll::add(&self.set, fd, data, EventFlags::IN)?)
        }

        fn writable(&mut self, fd: BorrowedFd<'_>, token: usize, on: bool) -> io::Result<()> {
            let data = EventData::new_u64(token as u64);
            let flags = if on {
                EventFlags::IN | EventFlags::OUT
            } else {
                EventFlags::IN
            };
            Ok(epoll::modify(&self.set, fd, data, flags)?)
        }

        fn remove(&mut self, fd: BorrowedFd<'_>, _: usize, _: bool) -> io::Result<()> {
            Ok(epoll::delete(&self.set, fd)?)
        }

        fn wait(&mut self, timeout: Option<Duration>, ready: &mut Vec<Ready>) -> io::Result<()> {
            let timeout = timeout.map(timespec);
            // On the stack: an event holds a pointer, and a buffer kept here would not be `Send`.
            let mut room = [const { MaybeUninit::<Event>::uninit() }; BATCH];
            let events = loop {
                match epoll::wait(&self.set, &mut room, timeout.as_ref()) {
                    Err(Errno::INTR) => {}
                    Err(error) => return Err(error.into()),
                    Ok((events, _)) => break events,
                }
            };
            for event in events.iter() {
                // By value: the struct is packed on some targets.
                let (flags, data) = (event.flags, event.data);
                let gone = EventFlags::HUP | EventFlags::ERR | EventFlags::RDHUP;
                ready.push(Ready {
                    token: data.u64() as usize,
                    readable: flags.intersects(EventFlags::IN | gone),
                    writable: flags.contains(EventFlags::OUT),
                });
            }
            Ok(())
        }
    }
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "openbsd",
    target_os = "netbsd"
))]
mod kqueue {
    use super::{Ready, Wait};
    use rustix::event::kqueue::{kevent, kqueue, Event, EventFilter, EventFlags};
    use rustix::io::Errno;
    use std::io;
    use std::mem::MaybeUninit;
    use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd};
    use std::time::Duration;

    /// The events one wait takes: more that are ready come with the next.
    const BATCH: usize = 64;

    pub(in super::super) struct Kqueue {
        set: OwnedFd,
    }

    impl Kqueue {
        /// One change to the set, with nothing waited for.
        fn change(&self, filter: EventFilter, flags: EventFlags, token: usize) -> io::Result<()> {
            let change = [Event::new(filter, flags, token as *mut _)];
            let mut none: [Event; 0] = [];
            // SAFETY: a reader or listener is removed before it closes; `waiter` drops first.
            #[expect(
                unsafe_code,
                reason = "rustix marks kevent unsafe for the lifetime of the descriptors it names"
            )]
            let changed = unsafe { kevent(&self.set, &change, &mut none, None) };
            changed.map(drop).map_err(io::Error::from)
        }
    }

    impl Wait for Kqueue {
        fn new() -> io::Result<Self> {
            let set = kqueue()?;
            Ok(Kqueue { set })
        }

        fn add(&mut self, fd: BorrowedFd<'_>, token: usize) -> io::Result<()> {
            self.change(EventFilter::Read(fd.as_raw_fd()), EventFlags::ADD, token)
        }

        fn writable(&mut self, fd: BorrowedFd<'_>, token: usize, on: bool) -> io::Result<()> {
            let flags = if on {
                EventFlags::ADD
            } else {
                EventFlags::DELETE
            };
            self.change(EventFilter::Write(fd.as_raw_fd()), flags, token)
        }

        fn remove(&mut self, fd: BorrowedFd<'_>, token: usize, writable: bool) -> io::Result<()> {
            // The read filter goes even if the write one could not: the first error is returned.
            let write = if writable {
                self.change(
                    EventFilter::Write(fd.as_raw_fd()),
                    EventFlags::DELETE,
                    token,
                )
            } else {
                Ok(())
            };
            let read = self.change(EventFilter::Read(fd.as_raw_fd()), EventFlags::DELETE, token);
            write.and(read)
        }

        fn wait(&mut self, timeout: Option<Duration>, ready: &mut Vec<Ready>) -> io::Result<()> {
            // On the stack: an event holds a pointer, and a buffer kept here would not be `Send`.
            let mut room = [const { MaybeUninit::<Event>::uninit() }; BATCH];
            let events = loop {
                // SAFETY: no change is made: the call names no descriptor.
                #[expect(
                    unsafe_code,
                    reason = "rustix marks kevent unsafe for the descriptors a change names"
                )]
                let waited = unsafe { kevent(&self.set, &[], &mut room, timeout) };
                match waited {
                    Err(Errno::INTR) => {}
                    Err(error) => return Err(error.into()),
                    Ok((events, _)) => break events,
                }
            };
            for event in events.iter() {
                let writable = matches!(event.filter(), EventFilter::Write(_));
                // The end of the stream and an error come on a filter: its read or write finds it.
                ready.push(Ready {
                    token: event.udata() as usize,
                    readable: !writable,
                    writable,
                });
            }
            Ok(())
        }
    }
}

#[cfg(any(
    test,
    not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "openbsd",
        target_os = "netbsd"
    ))
))]
mod polled {
    use super::{timespec, Ready, Wait};
    use rustix::event::{poll, PollFd, PollFlags};
    use rustix::io::Errno;
    use std::io;
    use std::os::fd::{BorrowedFd, OwnedFd};
    use std::time::Duration;

    /// `poll` over a list: each wait costs the whole list. For a system with neither of the others.
    pub(in super::super) struct Polled {
        /// A duplicate of each descriptor, so that the list holds no borrowed one across waits.
        entries: Vec<(OwnedFd, usize, bool)>,
    }

    impl Wait for Polled {
        fn new() -> io::Result<Self> {
            Ok(Polled {
                entries: Vec::new(),
            })
        }

        fn add(&mut self, fd: BorrowedFd<'_>, token: usize) -> io::Result<()> {
            self.entries.push((fd.try_clone_to_owned()?, token, false));
            Ok(())
        }

        fn writable(&mut self, _: BorrowedFd<'_>, token: usize, on: bool) -> io::Result<()> {
            for entry in self.entries.iter_mut().filter(|entry| entry.1 == token) {
                entry.2 = on;
            }
            Ok(())
        }

        fn remove(&mut self, _: BorrowedFd<'_>, token: usize, _: bool) -> io::Result<()> {
            self.entries.retain(|entry| entry.1 != token);
            Ok(())
        }

        fn wait(&mut self, timeout: Option<Duration>, ready: &mut Vec<Ready>) -> io::Result<()> {
            let timeout = timeout.map(timespec);
            let mut waits: Vec<PollFd<'_>> = Vec::with_capacity(self.entries.len());
            for (fd, _, writable) in &self.entries {
                let wanted = if *writable {
                    PollFlags::IN | PollFlags::OUT
                } else {
                    PollFlags::IN
                };
                waits.push(PollFd::new(fd, wanted));
            }
            loop {
                match poll(&mut waits, timeout.as_ref()) {
                    Err(Errno::INTR) => {}
                    Err(error) => return Err(error.into()),
                    Ok(_) => break,
                }
            }
            let gone = PollFlags::HUP | PollFlags::ERR;
            for (wait, (_, token, _)) in waits.iter().zip(&self.entries) {
                let got = wait.revents();
                if !got.is_empty() {
                    ready.push(Ready {
                        token: *token,
                        readable: got.intersects(PollFlags::IN | gone),
                        writable: got.contains(PollFlags::OUT),
                    });
                }
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::os::fd::AsFd;
    use std::os::unix::net::UnixStream;

    const NOW: Option<Duration> = Some(Duration::ZERO);

    fn ready_now<W: Wait>(set: &mut W) -> Vec<Ready> {
        let mut ready = Vec::new();
        set.wait(NOW, &mut ready).expect("a wait");
        ready.sort_by_key(|ready| (ready.token, ready.writable));
        ready
    }

    /// What the server relies on: by level, writable only when asked, nothing once removed.
    fn reports_by_level<W: Wait>() {
        let mut set = W::new().expect("a set");
        let (mut ours, mut theirs) = UnixStream::pair().expect("a pair");
        let (other, _kept) = UnixStream::pair().expect("a pair");
        set.add(ours.as_fd(), 7).expect("added");
        set.add(other.as_fd(), 9).expect("added");
        assert_eq!(
            ready_now(&mut set),
            [],
            "nothing to read, and writable not asked for"
        );

        theirs.write_all(b"ab").expect("written");
        let readable = |token| Ready {
            token,
            readable: true,
            writable: false,
        };
        assert_eq!(ready_now(&mut set), [readable(7)]);
        let mut one = [0u8; 1];
        ours.read_exact(&mut one).expect("read");
        assert_eq!(ready_now(&mut set), [readable(7)], "a byte is left: again");
        ours.read_exact(&mut one).expect("read");
        assert_eq!(ready_now(&mut set), []);

        set.writable(ours.as_fd(), 7, true).expect("asked");
        let got = ready_now(&mut set);
        assert!(got.iter().all(|ready| ready.token == 7), "{got:?}");
        assert!(got.iter().any(|ready| ready.writable), "{got:?}");
        set.writable(ours.as_fd(), 7, false).expect("asked no more");
        assert_eq!(ready_now(&mut set), []);

        drop(theirs);
        let got = ready_now(&mut set);
        assert!(got.contains(&readable(7)), "the peer closed: {got:?}");
        set.remove(ours.as_fd(), 7, false).expect("removed");
        assert_eq!(ready_now(&mut set), []);
        set.remove(other.as_fd(), 9, false).expect("removed");
    }

    #[test]
    fn the_systems_set_reports_by_level() {
        reports_by_level::<Waiter>();
    }

    #[test]
    fn the_list_for_poll_reports_by_level() {
        reports_by_level::<polled::Polled>();
    }
}
