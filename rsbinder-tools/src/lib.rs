// Copyright 2022 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Library half of `rsbinder-tools`.
//!
//! The CLI binaries (`rsb_hub`, `rsb_service`, `rsb_device`) stay thin;
//! anything worth unit-testing on its own lives here. Today that is the
//! service manager's configuration ([`config`] — access control, service
//! declarations, on-demand activation), its readiness notification
//! ([`notify`]), and how each binary writes to stderr, as a command or as a
//! daemon ([`logging`]). See `plans/6-rsb-hub-linux.md`. With the `topic`
//! feature, the commands of `rsb_service topic` too (`topic_cmd`).

// Library code returns errors; tests may unwrap (plan 13).
#![cfg_attr(not(test), deny(clippy::unwrap_used))]
// Every allow outside tests says why (plan 13-1).
#![cfg_attr(not(test), deny(clippy::allow_attributes_without_reason))]

pub mod access;
#[cfg(feature = "broker")]
pub mod broker;
pub mod config;
pub mod logging;
pub mod notify;
pub mod nss;
#[cfg(feature = "topic")]
pub mod topic_cmd;
