// Copyright 2026 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The `MESH_SUMMARY` line `mesh_node` prints, as the mesh tests read it.

use std::io::{BufRead, BufReader};
use std::process::Child;

/// One parsed `MESH_SUMMARY` line.
#[derive(Debug, Default)]
pub struct Summary {
    pub name: String,
    pub role: String,
    pub tx: u64,
    pub rx: u64,
    pub errors: u64,
    pub integrity_fail: u64,
    pub peer_gone: u64,
    pub served_rx: i64,
}

pub fn parse_summary(line: &str) -> Option<Summary> {
    let rest = line.strip_prefix("MESH_SUMMARY ")?;
    let mut s = Summary::default();
    for kv in rest.split_whitespace() {
        let (k, v) = kv.split_once('=')?;
        match k {
            "name" => s.name = v.to_string(),
            "role" => s.role = v.to_string(),
            "tx" => s.tx = v.parse().ok()?,
            "rx" => s.rx = v.parse().ok()?,
            "errors" => s.errors = v.parse().ok()?,
            "integrity_fail" => s.integrity_fail = v.parse().ok()?,
            "peer_gone" => s.peer_gone = v.parse().ok()?,
            "served_rx" => s.served_rx = v.parse().ok()?,
            _ => {}
        }
    }
    Some(s)
}

/// Run a spawned node to completion, returning its parsed summary.
/// stdout is streamed so a hung child can't fill a pipe buffer.
pub fn wait_summary(mut child: Child, who: &str) -> Summary {
    let stdout = child.stdout.take().expect("child stdout");
    let reader = BufReader::new(stdout);
    let mut summary: Option<Summary> = None;
    for line in reader.lines().map_while(std::result::Result::ok) {
        if let Some(s) = parse_summary(&line) {
            summary = Some(s);
        }
    }
    let status = child.wait().expect("wait child");
    assert!(status.success(), "node {who} exited with {status:?}");
    summary.unwrap_or_else(|| panic!("node {who} produced no MESH_SUMMARY"))
}
