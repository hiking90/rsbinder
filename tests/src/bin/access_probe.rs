// Copyright 2026 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Plan 6-6 STAGE3 probe: `checkServiceAccess` with the permission as a raw string.
//!
//! `rsb access` and `hub::try_check_service_access` take the permission as
//! one of three values; what a service manager answers to a string outside
//! them needs the generated proxy. One line on stdout:
//!
//! ```text
//! RESULT true
//! RESULT EXCEPTION <ExceptionCode> <message>
//! RESULT TRANSACTION <StatusCode>
//! ```
//!
//! ```text
//! access_probe SID PID UID NAME PERMISSION
//! ```

use rsbinder::hub::{self, android_16::IServiceManager, CallerContext};
use rsbinder::{ExceptionCode, ProcessState};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [sid, pid, uid, name, permission] = args.as_slice() else {
        eprintln!("usage: access_probe SID PID UID NAME PERMISSION");
        std::process::exit(2);
    };
    let subject = CallerContext {
        sidName: sid.clone(),
        debugPid: pid.parse().expect("PID is a number"),
        uid: i32::from_ne_bytes(uid.parse::<u32>().expect("UID is a number").to_ne_bytes()),
    };
    ProcessState::init_default().expect("binder device");
    let manager = hub::default().expect("service manager");
    let hub::ServiceManager::Android16(proxy) = &*manager else {
        println!("RESULT NOT-ANDROID-16");
        return;
    };
    match proxy.checkServiceAccess(&subject, name, permission) {
        Ok(answer) => println!("RESULT {answer}"),
        Err(status) if status.exception_code() == ExceptionCode::TransactionFailed => {
            println!("RESULT TRANSACTION {:?}", status.transaction_error());
        }
        Err(status) => println!(
            "RESULT EXCEPTION {:?} {}",
            status.exception_code(),
            status.message().unwrap_or("")
        ),
    }
}
