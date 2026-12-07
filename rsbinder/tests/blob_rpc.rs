// Copyright 2026 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Plan 10-2 AC-2.4 / AC-2.5: a blob over a real Unix-socket RPC
//! session, with and without file-descriptor passing.
//!
//! The unit tests next to `rsbinder::blob` write and read a blob in one
//! process, where the "shared region" never leaves it. Here the fd
//! crosses `SCM_RIGHTS` to another session and is mapped there — and the
//! same payload over a session with **no** fd mode has to arrive inline
//! instead, which is the degrade AOSP spells `!mAllowFds` and the reason
//! a blob needs no transport-specific handling.

#![cfg(all(
    feature = "rpc",
    any(target_os = "linux", target_os = "android", target_os = "macos")
))]

use rsbinder::blob::BLOB_INPLACE_LIMIT;
use rsbinder::rpc::{FileDescriptorTransportMode as FdMode, RpcServerHandle, RpcSession};
use rsbinder::{
    Binder, Interface, Parcel, Remotable, Result as RsResult, TransactionCode,
    FIRST_CALL_TRANSACTION,
};

const DESCRIPTOR: &str = "rsbinder.test.blob.IBlob";
/// Reply: one blob of the length the request asks for.
const GET_BLOB: TransactionCode = FIRST_CALL_TRANSACTION;

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

struct BlobSvc;

impl Interface for BlobSvc {}

impl Remotable for BlobSvc {
    fn descriptor() -> &'static str {
        DESCRIPTOR
    }

    fn on_transact(
        &self,
        code: TransactionCode,
        reader: &mut Parcel,
        reply: &mut Parcel,
    ) -> RsResult<()> {
        match code {
            GET_BLOB => {
                let len: i32 = reader.read()?;
                // Inline vs region is decided by the parcel written into, not the service.
                reply.write_blob(&pattern(len as usize), false)
            }
            _ => Err(rsbinder::StatusCode::UnknownTransaction),
        }
    }

    fn on_dump(&self, _w: &mut dyn std::io::Write, _a: &[String]) -> RsResult<()> {
        Ok(())
    }
}

mod bound;
mod common;

use bound::Bound;

/// Ask for `len` bytes and return `(payload, went_inline)`.
fn fetch(session: &RpcSession, len: usize) -> (Vec<u8>, bool) {
    let root = session.get_root().expect("get_root");
    let remote = root.as_remote().expect("an RPC root is a proxy");
    let mut data = remote.prepare_transact(true).expect("prepare_transact");
    data.write(&(len as i32)).expect("write len");
    let mut reply = remote
        .submit_transact(GET_BLOB, &data, 0)
        .expect("submit_transact")
        .expect("a twoway call has a reply");
    reply.set_data_position(0);
    let blob = reply.read_blob().expect("read_blob");
    assert_eq!(blob.len(), len);
    (blob.to_vec().expect("to_vec"), blob.inline().is_some())
}

fn serve(tag: &str, fd_mode: bool) -> (Bound, RpcServerHandle, RpcSession) {
    let bound = Bound::new(format!("rsb_blob_{tag}_{}", common::unique()));
    if fd_mode {
        bound
            .server
            .set_supported_fd_modes(&[FdMode::None, FdMode::Unix]);
    }
    bound
        .server
        .set_root(Interface::as_binder(&Binder::new(BlobSvc)))
        .expect("set_root");
    let bg = bound.run();
    let session = bound.connect(fd_mode);
    (bound, bg, session)
}

/// AC-2.4: with fd passing, an over-limit payload arrives as a region mapped via `SCM_RIGHTS`.
#[test]
fn a_large_blob_crosses_a_unix_session_as_a_region() {
    let (bound, bg, session) = serve("fd", true);

    let len = BLOB_INPLACE_LIMIT + 4096;
    let (payload, inline) = fetch(&session, len);
    assert_eq!(payload, pattern(len));
    assert!(!inline, "with fd passing a large blob must go shared");

    // Under the limit it is inline whatever the transport can do.
    let small = BLOB_INPLACE_LIMIT - 1;
    let (payload, inline) = fetch(&session, small);
    assert_eq!(payload, pattern(small));
    assert!(inline, "a small blob is inline");

    session.close_session();
    bound.finish(bg);
}

/// AC-2.5 (e2e): with no fd mode the parcel itself inlines the payload — AOSP's `!mAllowFds`.
#[test]
fn a_large_blob_falls_back_to_inline_without_fd_passing() {
    let (bound, bg, session) = serve("nofd", false);

    let len = BLOB_INPLACE_LIMIT + 4096;
    let (payload, inline) = fetch(&session, len);
    assert_eq!(payload, pattern(len));
    assert!(
        inline,
        "with no fd mode a large blob must degrade to inline"
    );

    session.close_session();
    bound.finish(bg);
}

/// A token other than the service's descriptor is a `BadType` status; the session serves on.
#[test]
fn a_wrong_interface_token_is_refused_and_the_session_serves_on() {
    let (bound, bg, session) = serve("token", false);

    let root = session.get_root().expect("get_root");
    let remote = root.as_remote().expect("an RPC root is a proxy");
    let mut data = remote
        .prepare_request("wrong.IFace")
        .expect("prepare_request");
    data.write(&16i32).expect("write len");
    assert_eq!(
        remote.submit_transact(GET_BLOB, &data, 0).err(),
        Some(rsbinder::StatusCode::BadType)
    );

    // `fetch` writes the token the root states: the same session answers.
    assert_eq!(fetch(&session, 16).0, pattern(16));

    session.close_session();
    bound.finish(bg);
}
