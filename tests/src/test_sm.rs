#![allow(dead_code, unused_imports)]

use env_logger::Env;

pub use rsbinder::*;

include!(concat!(env!("OUT_DIR"), "/test_aidl.rs"));

pub(crate) use android::aidl::tests::sm::IFoo::{BnFoo, BpFoo, IFoo};

pub(crate) struct IFooService {}

impl rsbinder::Interface for IFooService {}

impl IFoo for IFooService {
    // Implement the echo method.
    fn hello(&self) -> rsbinder::BinderResult<()> {
        Ok(())
    }
}

use super::*;
use std::sync::OnceLock;

fn setup() {
    // static INIT: OnceLock<bool> = OnceLock::new();

    // let _ = INIT.get_or_init(|| {
    //     env_logger::init();
    //     rsbinder::ProcessState::init(rsbinder::DEFAULT_BINDER_PATH, 0);
    //     true
    // });
}

#[test]
#[cfg_attr(
    not(any(target_os = "linux", target_os = "android", feature = "broker")),
    ignore = "requires /dev/binder"
)]
fn test_add_service() -> rsbinder::Result<()> {
    setup();

    let service = BnFoo::new_binder(IFooService {});
    assert!(hub::add_service("", service.as_binder()).is_err());

    assert_eq!(hub::add_service("foo", service.as_binder()), Ok(()));

    // The maximum length of service name is 127.
    let s = "a".repeat(127);
    assert!(hub::add_service(&s, service.as_binder()).is_ok());

    // Android 10's C service manager prepends new entries and answers a
    // listing out of a 256-byte buffer, which this name overflows. The
    // entry then reads back empty; it must not end the listing, or "foo"
    // and everything else behind it would disappear.
    let listed = hub::list_services(hub::DUMP_FLAG_PRIORITY_DEFAULT);
    assert!(
        listed.iter().any(|name| name == "foo"),
        "\"foo\" is missing from the {} listed: {listed:?}",
        listed.len()
    );

    let s = "a".repeat(128);
    assert!(hub::add_service(&s, service.as_binder()).is_err());

    // Weird characters are not allowed — except by Android 10's C service
    // manager, whose `do_add_service` checks the length and nothing else.
    #[cfg(target_os = "android")]
    let validates_name = get_android_sdk_version() != hub::sdk_versions::ANDROID_10;
    #[cfg(not(target_os = "android"))]
    let validates_name = true;
    assert_eq!(
        hub::add_service("happy$foo$fo", service.as_binder()).is_err(),
        validates_name
    );

    // Overwrite the service
    assert_eq!(hub::add_service("foo", service.as_binder()), Ok(()));

    Ok(())
}

#[test]
#[cfg_attr(
    not(any(target_os = "linux", target_os = "android", feature = "broker")),
    ignore = "requires /dev/binder"
)]
fn test_get_check_list_service() -> rsbinder::Result<()> {
    setup();

    // The service manager registers itself as "manager" from Android 11
    // on (`cmds/servicemanager/main.cpp`); the C one on Android 10 does not.
    #[cfg(target_os = "android")]
    if get_android_sdk_version() != hub::sdk_versions::ANDROID_10 {
        let manager_name = "manager";
        let binder = hub::try_get_service(manager_name).expect("service manager");
        assert!(binder.is_some());

        let binder = hub::check_service(manager_name);
        assert!(binder.is_some());
    }

    let unknown_name = "unknown_service";
    let binder = hub::try_get_service(unknown_name).expect("service manager");
    assert!(binder.is_none());
    let binder = hub::check_service(unknown_name);
    assert!(binder.is_none());

    let services = hub::list_services(hub::DUMP_FLAG_PRIORITY_DEFAULT);
    assert!(!services.is_empty());

    Ok(())
}

#[test]
#[cfg_attr(
    not(any(target_os = "linux", target_os = "android", feature = "broker")),
    ignore = "requires /dev/binder"
)]
fn test_notifications() -> rsbinder::Result<()> {
    setup();

    struct MyServiceCallback {}
    impl rsbinder::Interface for MyServiceCallback {}
    impl hub::IServiceCallback for MyServiceCallback {
        fn onRegistration(
            &self,
            name: &str,
            service: &rsbinder::SIBinder,
        ) -> rsbinder::BinderResult<()> {
            println!("onRegistration: {name} {service:?}");
            Ok(())
        }
    }

    let callback = hub::BnServiceCallback::new_binder(MyServiceCallback {});

    // Notifications are not supported on Android 10's C service manager —
    // the hub answers EX_UNSUPPORTED_OPERATION. Verify that contract instead
    // of trying to register.
    #[cfg(target_os = "android")]
    if get_android_sdk_version() == hub::sdk_versions::ANDROID_10 {
        let unsupported = |result: rsbinder::BinderResult<()>| {
            result.err().map(|status| status.exception_code())
                == Some(rsbinder::ExceptionCode::UnsupportedOperation)
        };
        assert!(unsupported(hub::register_for_notifications(
            "mytest_service",
            &callback
        )));
        assert!(unsupported(hub::unregister_for_notifications(
            "mytest_service",
            &callback
        )));
        assert!(unsupported(hub::watch("mytest_service", |_| {}).map(drop)));
        return Ok(());
    }

    hub::register_for_notifications("mytest_service", &callback)?;
    hub::unregister_for_notifications("mytest_service", &callback)?;
    drop(hub::watch("mytest_service", |_| {})?);

    Ok(())
}

#[test]
#[cfg_attr(
    not(any(target_os = "linux", target_os = "android", feature = "broker")),
    ignore = "requires /dev/binder"
)]
fn test_others() -> rsbinder::Result<()> {
    setup();

    // is_declared is not implemented in Android 10's C service manager;
    // the hub returns false for any name there.
    assert!(!hub::is_declared("android.debug.IAdbManager/default"));

    #[cfg(target_os = "android")]
    if get_android_sdk_version() == hub::sdk_versions::ANDROID_10 {
        assert!(!hub::is_declared("manager"));
        assert!(!hub::is_declared(""));
        assert!(hub::get_declared_instances("android.os.IServiceManager").is_empty());
        assert!(hub::get_connection_info("manager").is_none());
        // A method the protocol lacks stays `UnknownTransaction`, not `FailedTransaction`.
        assert_eq!(
            hub::get_service_debug_info().err(),
            Some(StatusCode::UnknownTransaction)
        );
    }

    Ok(())
}
