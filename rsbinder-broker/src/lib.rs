// Copyright 2026 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! A user-space stand-in for the binder driver (**Experimental**).
//!
//! On a system without the binder driver, an rsbinder process connects to a
//! broker over a Unix stream socket instead of opening `/dev/binder`, and
//! sends it the commands it would have written to the driver. The broker
//! does the driver's work between processes: it translates handles, records
//! the caller of each transaction, counts references, reports deaths, and
//! routes a transaction to a thread of its target.
//!
//! This path is rsbinder's own: Android's libbinder speaks to the kernel
//! driver only, so no Android process can connect to a broker. What crosses
//! it is unchanged — a `Parcel` in the kernel layout and the same AIDL
//! transaction codes — which is what lets everything above the driver in
//! rsbinder run on it as it runs on the kernel.
//!
//! [`wire`] is the frames the two sides exchange, and [`socket`] how they
//! and their file descriptors go over a Unix socket. Behind the feature
//! `broker` are `broker`, the state that routes the frames, and `server`,
//! which runs that state on its sockets: a process that only connects to a
//! broker needs neither.

#![warn(missing_docs)]
#![cfg_attr(not(test), deny(clippy::unwrap_used))]
#![cfg_attr(not(test), deny(clippy::allow_attributes_without_reason))]
#![deny(unsafe_code)]

#[cfg(feature = "broker")]
pub mod broker;
#[cfg(feature = "broker")]
mod peer;
#[cfg(feature = "broker")]
pub mod server;
pub mod socket;
pub mod wire;
