// Copyright 2026 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Plan 6-6 AC-B2: `checkServiceAccess` sent to a service manager that does
//! not have the method.
//!
//! `android-16.0.0_r1` and `r2` end `IServiceManager` at
//! `getServiceDebugInfo`, share SDK 36 with the releases that have the
//! method, and so are told from them by the answer alone. The remote here
//! is a binder of `IServiceManager`'s descriptor that knows no transaction
//! code, reached over an RPC session so that no binder device and no
//! second process is needed. The method answered is in
//! `tests/scripts/run_hub_policy_ac.sh`.

#![cfg(feature = "rpc")]

use rsbinder::hub::{self, CallerContext, ServicePermission};
use rsbinder::rpc::{RpcClientConfig, RpcServer, RpcSession};
use rsbinder::{
    Binder, ExceptionCode, Interface, Parcel, Proxy, Remotable, Result, StatusCode, TransactionCode,
};

/// Passes the interface check a proxy's call starts with, then has no such method.
struct NoSuchMethod;

impl Interface for NoSuchMethod {}

impl Remotable for NoSuchMethod {
    fn descriptor() -> &'static str {
        "android.os.IServiceManager"
    }
    fn on_transact(&self, _: TransactionCode, _: &mut Parcel, _: &mut Parcel) -> Result<()> {
        Err(StatusCode::UnknownTransaction)
    }
    fn on_dump(&self, _: &mut dyn std::io::Write, _: &[String]) -> Result<()> {
        Ok(())
    }
}

#[test]
fn a_service_manager_without_the_method_answers_unknown_transaction() {
    let mut path = std::env::temp_dir();
    path.push(format!("rsb_access_{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&path);

    let server = RpcServer::setup_unix_server(&path).expect("bind");
    server.set_android13plus(2);
    server
        .set_root(Interface::as_binder(&Binder::new(NoSuchMethod)))
        .expect("set_root");
    let _server = server.run_background().expect("run_background");
    let client =
        RpcSession::setup_client_android13plus_with_config(RpcClientConfig::unix(&path, 2))
            .expect("connect");
    let root = client.get_root().expect("get_root");

    let proxy = hub::android_16::BpServiceManager::from_binder(root).expect("a remote binder");
    let manager = hub::ServiceManager::Android16(proxy);
    let subject = CallerContext {
        sidName: "u:r:su:s0".into(),
        debugPid: 0,
        uid: 0,
    };
    for permission in [
        ServicePermission::Add,
        ServicePermission::Find,
        ServicePermission::List,
    ] {
        let status = manager
            .try_check_service_access(&subject, "adb", permission)
            .expect_err("no such method");
        assert_eq!(
            status.transaction_error(),
            StatusCode::UnknownTransaction,
            "{permission:?}: {status}"
        );
        assert_eq!(status.exception_code(), ExceptionCode::TransactionFailed);
    }
    let _ = std::fs::remove_file(&path);
}
