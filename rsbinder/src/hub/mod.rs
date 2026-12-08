// Copyright 2022 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! # Service Hub and Manager Implementations
//!
//! This module provides a unified interface to interact with Android's Service Manager
//! across different Android API versions. It abstracts version differences and provides
//! both common functionality and version-specific access when needed.
//!
//! ## Version Compatibility
//!
//! Android's Service Manager interface has evolved across different Android versions.
//! This hub module abstracts these differences and provides a consistent API
//! for the most common operations needed by applications.
//!
//! The hub exposes common functionality available across all supported Android versions.
//! For version-specific features, use the specific version modules directly
//! (e.g., `android_16`, `android_14`, etc.).
//!
//! Version and protocol are not the same thing here. Android 17 reuses
//! Android 16's interface, and Android 15 has two of its own —
//! `android-15.0.0_r6` inserted a method in the middle and shifted every
//! transaction code after it while keeping SDK 35. `hub::default` measures
//! which one an Android 15 device speaks; see the `android_15` module for
//! the split.
//!
//! ## Usage
//!
//! ### Common API (Version-Agnostic)
//!
//! ```rust,no_run
//! use rsbinder::hub;
//!
//! // Client startup: block until the service is registered, then use it.
//! let service = hub::wait_for_service("example_service");
//!
//! // Non-blocking probe: returns immediately, `None` if not registered yet.
//! let maybe = hub::check_service("example_service");
//!
//! // List all registered services.
//! let services = hub::list_services(hub::DUMP_FLAG_PRIORITY_ALL);
//! ```
//!
//! The typed variants (`*_interface`) cast straight to a `Strong<dyn IFoo>`:
//!
//! ```ignore
//! let foo: Strong<dyn IFoo> = hub::wait_for_interface("example_service")?;
//! ```
//!
//! ### Choosing a lookup function
//!
//! The lookup family differs only in *how it waits* and *how it encodes
//! "not registered"*. Pick by the column you need:
//!
//! | Function | Returns | Not registered | SM unreachable | Cast mismatch |
//! |---|---|---|---|---|
//! | [`check_service`](crate::hub::check_service) | `Option<SIBinder>` | `None` | `None` | — |
//! | [`check_interface`](crate::hub::check_interface) | `Result<Strong<T>>` | `Err(NameNotFound)` | [`default`](crate::hub::default)'s `Err(..)` if it fails, else `Err(NameNotFound)` | `Err(BadType)` |
//! | [`try_get_service`](crate::hub::try_get_service) | `BinderResult<Option<SIBinder>>` | `Ok(None)` | `Err(..)` | — |
//! | [`try_get_interface`](crate::hub::try_get_interface) | `BinderResult<Option<Strong<T>>>` | `Ok(None)` | `Err(..)` | `Err(BadType)` |
//! | [`wait_for_service`](crate::hub::wait_for_service) | `Option<SIBinder>` | *blocks*; `None` on give-up | `None` | — |
//! | [`wait_for_interface`](crate::hub::wait_for_interface) | `Result<Strong<T>>` | *blocks*; `Err(NameNotFound)` on give-up | [`default`](crate::hub::default)'s `Err(..)` if it fails, else `Err(NameNotFound)` | `Err(BadType)` |
//!
//! Use `wait_*` for a dependency expected to appear (client startup),
//! `check_*` for an optional service probed once, and `try_*` when you must
//! tell "not registered" (`Ok(None)`) apart from "service manager
//! unreachable" (`Err`). One caveat on `check_*`: on Android 15 r6+
//! (`android_15`) it is carried by `getService`, which makes the service
//! manager try to start an unregistered lazy service — see the docs on
//! `hub::android_15::check_service` (an Android-only module, so not
//! linkable from a host build). On the Android 10 legacy C service manager, which
//! cannot distinguish not-found from a transport failure, `try_get_service`
//! maps any failure of the lookup to `Ok(None)`; `try_get_interface` still
//! returns the error of the service's own descriptor query (below).
//!
//! Every `try_*` call of this module returns its error as the service
//! manager's [`Status`] (`BinderResult`), the type the service manager
//! answers with, and a `try_*` lookup that can find nothing returns
//! `Ok(None)` for it. A transport failure is a `Status` carrying the
//! [`StatusCode`]; `?` converts it into a `StatusCode` where one is needed.
//!
//! The `*_interface` functions cast with
//! [`SIBinder::into_interface_checked`](crate::SIBinder::into_interface_checked):
//! the first lookup of a service asks it for its interface descriptor, one
//! more two-way call, and a service that does not answer fails the lookup
//! with that call's error.
//!
//! ### Version-Specific API
//!
//! If you need to use version-specific features:
//!
//! ```rust,no_run
//! use rsbinder::hub;
//!
//! // For Android 16 specific functionality
//! #[cfg(all(target_os = "android", feature = "android_16"))]
//! {
//!     if let hub::ServiceManager::Android16(sm) = &*hub::default().unwrap() {
//!         let _svc = hub::android_16::get_service(sm, "example_service");
//!         // Use Android 16 specific methods on `sm` here
//!     }
//! }
//! ```
//!
//! ## Implementation notes
//!
//! ### Pre-16 callback forwarding
//!
//! `register_for_notifications`, `unregister_for_notifications` and
//! `register_client_callback` hand the caller's callback to a pre-16
//! service manager through a thin forwarder (`ForwardCallback`, which
//! implements both traits) that returns the original `SIBinder`, instead of
//! reconstructing a typed `Strong` of the per-version trait.
//!
//! Each `android_N::IServiceCallback` / `IClientCallback` is generated from
//! its own AIDL unit, so they are distinct trait types with independently
//! built vtables; transmuting a `Strong<dyn _>` (a `Box<dyn _>` fat
//! pointer) across them would dispatch through a foreign vtable, a layout
//! Rust does not guarantee. A `FromIBinder::try_from` round-trip is also
//! wrong: it rejects a *local* callback whose concrete native type differs
//! from the target version's (the descriptor matches but the `Inner<B>`
//! downcast fails), which is the normal case for this API.
//!
//! These calls only serialize the callback as its underlying `SIBinder`
//! (`Serialize for dyn _` calls `as_binder()` and nothing else), so the
//! forwarder is wire- and behavior-identical for local and proxy callbacks,
//! with no `unsafe`. `onRegistration` / `onClients` are unreachable on the
//! forwarder: it is only serialized and sent, and the kernel delivers
//! inbound notifications to the original binder node, never to this
//! transient local object.

use std::borrow::Borrow;
use std::sync::{Arc, OnceLock};

/// The debug-info and declared-instances helpers of `servicemanager_{12..15}`.
#[cfg(all(
    target_os = "android",
    any(
        feature = "android_12",
        feature = "android_13",
        feature = "android_14",
        feature = "android_15",
    )
))]
macro_rules! sm_declared_helpers {
    () => {
        pub use android::os::ServiceDebugInfo::ServiceDebugInfo;

        pub fn get_service_debug_info(sm: &BpServiceManager) -> Result<Vec<ServiceDebugInfo>> {
            sm.getServiceDebugInfo().map_err(|e| e.into())
        }

        /// Every declared instance of `iface`. An interface declared as
        /// `pack.age.IFoo/foo` contributes `"foo"` when asked for
        /// `pack.age.IFoo`. An error is reported as "none declared", matching
        /// the other lookup helpers here.
        pub fn get_declared_instances(sm: &BpServiceManager, iface: &str) -> Vec<String> {
            match sm.getDeclaredInstances(iface) {
                Ok(result) => result,
                Err(err) => {
                    log::error!("Failed to get_declared_instances({iface}): {err}");
                    Vec::new()
                }
            }
        }
    };
}
#[cfg(all(
    target_os = "android",
    any(
        feature = "android_12",
        feature = "android_13",
        feature = "android_14",
        feature = "android_15",
    )
))]
pub(crate) use sm_declared_helpers;

/// The connection-info helper of `servicemanager_{13..15}`.
#[cfg(all(
    target_os = "android",
    any(feature = "android_13", feature = "android_14", feature = "android_15",)
))]
macro_rules! sm_connection_info {
    () => {
        /// Connection info declared for `name`, if any.
        pub fn get_connection_info(
            sm: &BpServiceManager,
            name: &str,
        ) -> Option<android::os::ConnectionInfo::ConnectionInfo> {
            match sm.getConnectionInfo(name) {
                Ok(result) => result,
                Err(err) => {
                    log::error!("Failed to get_connection_info({name}): {err}");
                    None
                }
            }
        }
    };
}
#[cfg(all(
    target_os = "android",
    any(feature = "android_13", feature = "android_14", feature = "android_15",)
))]
pub(crate) use sm_connection_info;

/// Common body of `servicemanager_{11..15}`, plus `$extra`; `include!` the AIDL bindings first.
#[cfg(all(
    target_os = "android",
    any(
        feature = "android_11",
        feature = "android_12",
        feature = "android_13",
        feature = "android_14",
        feature = "android_15",
    )
))]
macro_rules! impl_sm_module_body {
    // No `check_service`: 15's `checkService` returns a `Service` union (see `servicemanager_15`).
    (@custom_check_service $($extra:tt)*) => {
        use crate::*;
        pub use android::os::IServiceManager::{
            BnServiceManager, BpServiceManager, IServiceManager,
            DUMP_FLAG_PRIORITY_ALL, DUMP_FLAG_PRIORITY_CRITICAL,
            DUMP_FLAG_PRIORITY_DEFAULT, DUMP_FLAG_PRIORITY_HIGH,
            DUMP_FLAG_PRIORITY_NORMAL, DUMP_FLAG_PROTO,
        };
        pub use android::os::IServiceCallback::{BnServiceCallback, IServiceCallback};
        pub use android::os::IClientCallback::{BnClientCallback, IClientCallback};

        /// Retrieve an existing service via a single `getService` wire call
        /// (one attempt; not blocking). Use `wait_for_service` to block until
        /// the service appears, or `check_service` for an explicit
        /// non-blocking lookup.
        ///
        /// `getService` carries an `@deprecated` javadoc from Android 15 on
        /// ("use getService2"), which the AIDL backend renders as
        /// `#[deprecated]`. This module keeps calling it deliberately: the
        /// `Service` union `getService2` returns has a payload that varies by
        /// release train, so `servicemanager_15` never parses it (see that
        /// module's docs). The `allow(deprecated)` is scoped to each call, not
        /// the crate, so a future deprecation elsewhere still warns; it is not
        /// an `expect` because the Android 11-14 AIDL has no `@deprecated`.
        #[allow(deprecated, reason = "lookups stay on `getService`; see above")]
        pub fn get_service(sm: &BpServiceManager, name: &str) -> Option<SIBinder> {
            match sm.getService(name) {
                Ok(result) => result,
                Err(err) => {
                    log::error!("Failed to get service {}: {:?}", name, err);
                    None
                }
            }
        }

        /// Like `get_service` but preserves a transport error instead of
        /// collapsing it to `None`, so a waiter can tell "not yet registered"
        /// (`Ok(None)`) from "service manager unreachable" (`Err`) — the
        /// distinction AOSP `realGetService` carries in its `Status`.
        #[allow(deprecated, reason = "lookups stay on `getService`; see `get_service`")]
        pub fn try_get_service(
            sm: &BpServiceManager,
            name: &str,
        ) -> std::result::Result<Option<SIBinder>, Status> {
            sm.getService(name)
        }

        /// Return a list of all currently running services.
        pub fn list_services(sm: &BpServiceManager, dump_priority: i32) -> Vec<String> {
            match sm.listServices(dump_priority) {
                Ok(result) => result,
                Err(err) => {
                    log::error!("Failed to list services: {}", err);
                    Vec::new()
                }
            }
        }

        pub fn add_service(
            sm: &BpServiceManager,
            identifier: &str,
            binder: SIBinder,
        ) -> std::result::Result<(), Status> {
            sm.addService(identifier, &binder, false, DUMP_FLAG_PRIORITY_DEFAULT)
        }

        /// Request a callback when a service is registered.
        pub fn register_for_notifications(
            sm: &BpServiceManager,
            name: &str,
            callback: &crate::Strong<dyn IServiceCallback>,
        ) -> std::result::Result<(), Status> {
            sm.registerForNotifications(name, callback)
        }

        /// Unregisters all requests for notifications for a specific callback.
        pub fn unregister_for_notifications(
            sm: &BpServiceManager,
            name: &str,
            callback: &crate::Strong<dyn IServiceCallback>,
        ) -> std::result::Result<(), Status> {
            sm.unregisterForNotifications(name, callback)
        }

        /// Register a callback for client (proxy) presence transitions on a
        /// lazy service. AOSP `IServiceManager::registerClientCallback`.
        pub fn register_client_callback(
            sm: &BpServiceManager,
            name: &str,
            service: &SIBinder,
            callback: &crate::Strong<dyn IClientCallback>,
        ) -> std::result::Result<(), Status> {
            sm.registerClientCallback(name, service, callback)
        }

        /// Attempt to unregister a service previously registered with
        /// `add_service`. AOSP `IServiceManager::tryUnregisterService`.
        pub fn try_unregister_service(
            sm: &BpServiceManager,
            name: &str,
            service: &SIBinder,
        ) -> std::result::Result<(), Status> {
            sm.tryUnregisterService(name, service)
        }

        /// Returns whether a given interface is declared on the device,
        /// even if it is not started yet. For instance, this could be a
        /// service declared in the VINTF manifest.
        pub fn is_declared(sm: &BpServiceManager, name: &str) -> bool {
            match sm.isDeclared(name) {
                Ok(result) => result,
                Err(err) => {
                    log::error!("Failed to is_declared({}): {}", name, err);
                    false
                }
            }
        }

        #[allow(deprecated, reason = "lookups stay on `getService`; see `get_service`")]
        pub fn get_interface<T: FromIBinder + ?Sized>(
            sm: &BpServiceManager,
            name: &str,
        ) -> Result<Strong<T>> {
            match sm.getService(name) {
                Ok(Some(service)) => service.into_interface_checked(),
                Ok(None) => {
                    log::error!("Service {} not found", name);
                    Err(StatusCode::NameNotFound)
                }
                Err(err) => {
                    log::error!("Failed to get interface {}: {}", name, err);
                    Err(StatusCode::NameNotFound)
                }
            }
        }

        $($extra)*
    };
    ($($extra:tt)*) => {
        $crate::hub::impl_sm_module_body! { @custom_check_service
            /// Retrieve an existing service called @a name from the service
            /// manager. Non-blocking. Returns null if the service does not
            /// exist.
            pub fn check_service(sm: &BpServiceManager, name: &str) -> Option<SIBinder> {
                match sm.checkService(name) {
                    Ok(result) => result,
                    Err(err) => {
                        log::error!("Failed to check service {}: {}", name, err);
                        None
                    }
                }
            }

            $($extra)*
        }
    };
}
#[cfg(all(
    target_os = "android",
    any(
        feature = "android_11",
        feature = "android_12",
        feature = "android_13",
        feature = "android_14",
        feature = "android_15",
    )
))]
pub(crate) use impl_sm_module_body;

#[cfg(all(target_os = "android", feature = "android_10"))]
mod servicemanager_10;
#[cfg(all(target_os = "android", feature = "android_10"))]
pub mod android_10 {
    pub use super::servicemanager_10::*;
}

#[cfg(all(target_os = "android", feature = "android_11"))]
mod servicemanager_11;
#[cfg(all(target_os = "android", feature = "android_11"))]
pub mod android_11 {
    pub use super::servicemanager_11::*;
}

#[cfg(all(target_os = "android", feature = "android_12"))]
mod servicemanager_12;
#[cfg(all(target_os = "android", feature = "android_12"))]
pub mod android_12 {
    pub use super::servicemanager_12::*;
}

#[cfg(all(target_os = "android", feature = "android_13"))]
mod servicemanager_13;
#[cfg(all(target_os = "android", feature = "android_13"))]
pub mod android_13 {
    pub use super::servicemanager_13::*;
}

#[cfg(all(target_os = "android", feature = "android_14"))]
mod servicemanager_14;
#[cfg(all(target_os = "android", feature = "android_14"))]
pub mod android_14 {
    pub use super::servicemanager_14::*;
}

#[cfg(test)]
mod numbering_pins;
#[cfg(all(target_os = "android", feature = "android_15"))]
mod servicemanager_15;
/// The Android 15 service-manager protocol **from `android-15.0.0_r6` on**.
///
/// # Two protocols, one SDK version
///
/// `android-15.0.0_r6` inserted `getService2` at index 1 of
/// `IServiceManager.aidl` and shifted every transaction code after it by one:
/// `checkService` 1 → 2, `addService` 2 → 3, `registerClientCallback`
/// 11 → 12, `tryUnregisterService` 12 → 13, `getServiceDebugInfo` 13 → 14.
/// The SDK version stayed 35, and the interface is not a frozen
/// `aidl_interface`, so nothing recorded the change. AOSP is unaffected —
/// `servicemanager` and `libbinder` ship in one image and move together —
/// but an out-of-tree client pins the numbers and has to be told which build
/// it is talking to.
///
/// This module is the second numbering; `android_14` is the first, which
/// serves `android-15.0.0_r1` through `r5`. **The feature name says 15
/// because that is the platform version, not because it covers all of it**;
/// enable `android_14` and `android_15` together to reach every Android 15
/// device. Neither can be chosen from the SDK version, so
/// [`default`] measures it: one argument-free transaction to
/// code 14, which is `getServiceDebugInfo()` here and past the end of the
/// interface there.
///
/// The numbering has not moved again through `android-15.0.0_r36`; only the
/// `Service` union's payload has (see below).
///
/// With only one of the two features compiled in, [`default`] refuses the
/// other numbering rather than addressing it: the wrong module's codes land
/// on real methods (`addService` on `checkService`, and so on — measured
/// against a real QPR2 `servicemanager`), so its calls fail one at a time as
/// `BAD_PARCELABLE` errors that say nothing about the cause. The refusal
/// names the missing feature instead. Only kernel-binder use through `hub`
/// is affected — the RPC transport does not go through the service manager.
///
/// # Why nothing here parses the `Service` union
///
/// `getService2` and `checkService` return `Service`, and that union is
/// *not* stable across the Android 15 release trains: `r6` declares
/// `{@nullable IBinder binder, @nullable IBinder accessor}`, while `r20`
/// through `r36` declare `{ServiceWithMetadata serviceWithMetadata,
/// @nullable IBinder accessor}`. The two shapes deserialize differently, and
/// nothing on the wire says which one a device sends.
///
/// So this module resolves services through `getService` (code 0) alone —
/// including `check_service`, which forwards to it. `getService` returns a
/// plain `@nullable IBinder` on every release in the range, and AOSP's own
/// AIDL comment records that it "is the same as checkService (returns
/// immediately) but exists for legacy purposes". Not parsing the union is
/// the design of this module, not an omission: it is what makes one module
/// cover `r6` through `r36`.
///
/// `getService2`/`checkService` are still generated — the transaction codes
/// depend on their being declared — and the vendored AIDL is
/// `android-15.0.0_r20` verbatim, so calling them directly will mis-parse on
/// an `r6`-era device. Use the functions in this module.
///
/// # Not supported
///
/// The union's `accessor` arm, and with it VINTF `<accessor>` resolution
/// over RPC. rsbinder's accessor bridge is Android 16 only
/// ([`android_16`]); reaching it from here would mean parsing the union.
#[cfg(all(target_os = "android", feature = "android_15"))]
pub mod android_15 {
    pub use super::servicemanager_15::*;
}

#[cfg(feature = "rpc")]
pub(crate) mod accessor_16;
#[cfg(feature = "rpc")]
pub(crate) mod accessor_register;
mod servicemanager_16;
pub mod android_16 {
    /// Expose the deterministic error-name decoder
    /// (and its `__fuzz_*` hook) so the libFuzzer target can drive it
    /// without re-implementing the i32→symbol map.
    #[cfg(all(feature = "rpc", feature = "fuzzing"))]
    pub use super::accessor_16::__fuzz_accessor_error_decode;
    #[cfg(feature = "rpc")]
    pub use super::accessor_16::{
        accessor_error_name, try_resolve_accessor, BnAccessor, BpAccessor, IAccessor,
        IAccessorDefault, IAccessorDefaultRef, ERROR_CONNECTION_INFO_NOT_FOUND,
        ERROR_FAILED_TO_CONNECT_EACCES, ERROR_FAILED_TO_CONNECT_TO_SOCKET,
        ERROR_FAILED_TO_CREATE_SOCKET, ERROR_UNSUPPORTED_SOCKET_FAMILY,
    };
    #[cfg(feature = "rpc")]
    #[expect(
        deprecated,
        reason = "re-exports the deprecated Option forms while they are kept"
    )]
    pub use super::{accessor_16::resolve_accessor, accessor_register::resolve_via_process_local};
    // Same `async` gate as the codegen re-export in `accessor_16`.
    #[cfg(all(feature = "rpc", feature = "async"))]
    pub use super::accessor_16::IAccessorAsyncService;
    /// Register-side public surface.
    #[cfg(feature = "rpc")]
    pub use super::accessor_register::{
        add_accessor_provider, create_accessor, remove_accessor_provider,
        try_resolve_via_process_local, AccessorAddrProvider, AccessorConnectError,
        AccessorProviderFn, AccessorProviderHandle, AccessorSockAddr, LocalAccessor,
    };
    pub use super::servicemanager_16::*;
}

use crate::*;

// Export Android 16 types as the default public API
pub use android_16::{
    BnClientCallback, BnServiceCallback, CallerContext, ConnectionInfo, IClientCallback,
    IServiceCallback, ServiceDebugInfo, DUMP_FLAG_PRIORITY_ALL, DUMP_FLAG_PRIORITY_CRITICAL,
    DUMP_FLAG_PRIORITY_DEFAULT, DUMP_FLAG_PRIORITY_HIGH, DUMP_FLAG_PRIORITY_NORMAL,
    DUMP_FLAG_PROTO,
};

/// A service manager permission, as [`ServiceManager::try_check_service_access`] asks about it.
///
/// The wire carries the SELinux permission's name; AOSP's NDK takes an enum
/// here too (`AServiceManager_PermissionType`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ServicePermission {
    /// Register a service under the name.
    Add,
    /// Look the name up.
    Find,
    /// Enumerate the registered names. No name scopes it.
    List,
}

impl ServicePermission {
    /// The string `checkServiceAccess` carries.
    fn wire(self) -> &'static str {
        match self {
            ServicePermission::Add => "add",
            ServicePermission::Find => "find",
            ServicePermission::List => "list",
        }
    }
}

/// Android SDK version constants
#[cfg(target_os = "android")]
pub mod sdk_versions {
    /// Android 17 (API level 37)
    pub const ANDROID_17: u32 = 37;
    /// Android 16 (API level 36)
    pub const ANDROID_16: u32 = 36;
    /// Android 15 (API level 35)
    pub const ANDROID_15: u32 = 35;
    /// Android 14 (API level 34)
    pub const ANDROID_14: u32 = 34;
    /// Android 13 (API level 33)
    pub const ANDROID_13: u32 = 33;
    /// Android 12L (API level 32)
    pub const ANDROID_12L: u32 = 32;
    /// Android 12 (API level 31)
    pub const ANDROID_12: u32 = 31;
    /// Android 11 (API level 30)
    pub const ANDROID_11: u32 = 30;
    /// Android 10 (API level 29)
    pub const ANDROID_10: u32 = 29;

    /// Minimum supported Android SDK version
    pub const MIN_SUPPORTED: u32 = ANDROID_10;
    /// Maximum supported Android SDK version
    pub const MAX_SUPPORTED: u32 = ANDROID_17;
}

/// ServiceManager provides a unified interface to interact with Android's Service Manager
/// across different Android versions.
///
/// This enum internally dispatches calls to the appropriate version-specific implementation
/// based on the detected Android version or the explicitly specified version.
///
/// For version-specific features not covered by the common API, cast to the specific
/// version's ServiceManager implementation or use the version-specific modules directly.
///
/// A variant is one wire generation of `IServiceManager`, and the set depends on the
/// target and the `android_*` features compiled in. The enum is `#[non_exhaustive]`: a
/// generation added later is a new variant, so a `match` outside this crate carries a
/// wildcard arm. A method appended to a generation is not one: `checkServiceAccess`
/// (`android-16.0.0_r3`) left the earlier transaction codes as they were, so
/// [`Android16`](Self::Android16) calls it and an older service manager answers
/// `UnknownTransaction`.
#[non_exhaustive]
pub enum ServiceManager {
    #[cfg(all(target_os = "android", feature = "android_10"))]
    Android10(android_10::BpServiceManager),
    #[cfg(all(target_os = "android", feature = "android_11"))]
    Android11(android_11::BpServiceManager),
    #[cfg(all(target_os = "android", feature = "android_12"))]
    Android12(android_12::BpServiceManager),
    #[cfg(all(target_os = "android", feature = "android_13"))]
    Android13(android_13::BpServiceManager),
    #[cfg(all(target_os = "android", feature = "android_14"))]
    Android14(android_14::BpServiceManager),
    /// Android 15 from `android-15.0.0_r6` on; earlier Android 15 builds are
    /// `Android14` (a different feature, so not linkable from here). Which
    /// one a device speaks is measured, not derived from the SDK version —
    /// see [`default`].
    #[cfg(all(target_os = "android", feature = "android_15"))]
    Android15(android_15::BpServiceManager),
    Android16(android_16::BpServiceManager),
}

impl std::fmt::Debug for ServiceManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let protocol = match self {
            #[cfg(all(target_os = "android", feature = "android_10"))]
            ServiceManager::Android10(_) => "android_10",
            #[cfg(all(target_os = "android", feature = "android_11"))]
            ServiceManager::Android11(_) => "android_11",
            #[cfg(all(target_os = "android", feature = "android_12"))]
            ServiceManager::Android12(_) => "android_12",
            #[cfg(all(target_os = "android", feature = "android_13"))]
            ServiceManager::Android13(_) => "android_13",
            #[cfg(all(target_os = "android", feature = "android_14"))]
            ServiceManager::Android14(_) => "android_14",
            #[cfg(all(target_os = "android", feature = "android_15"))]
            ServiceManager::Android15(_) => "android_15",
            ServiceManager::Android16(_) => "android_16",
        };
        f.debug_struct("ServiceManager")
            .field("protocol", &protocol)
            .finish_non_exhaustive()
    }
}

/// Which of Android 15's two service-manager numberings this device speaks ([`android_15`]).
#[cfg(all(
    target_os = "android",
    any(feature = "android_14", feature = "android_15")
))]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Android15Numbering {
    /// `android-15.0.0_r1`–`r5`: the Android 14 interface unchanged.
    Original,
    /// `android-15.0.0_r6`+: every code from `checkService` on moved up one.
    Shifted,
}

/// State-free: past the end pre-r6; r6+ runs `getServiceDebugInfo()`, an SELinux `list` check.
#[cfg(any(
    test,
    all(
        target_os = "android",
        any(feature = "android_14", feature = "android_15")
    )
))]
pub(crate) const ANDROID_15_PROBE_CODE: TransactionCode = 14;

/// Tells the two Android 15 numberings apart with one [`ANDROID_15_PROBE_CODE`] transaction.
#[cfg(all(
    target_os = "android",
    any(feature = "android_14", feature = "android_15")
))]
fn check_android_15_numbering(context: &SIBinder) -> Result<Android15Numbering> {
    // Cached: fixed per process, else a refused numbering re-probes on every `default()`.
    static PROBED: OnceLock<Android15Numbering> = OnceLock::new();
    if let Some(&numbering) = PROBED.get() {
        return Ok(numbering);
    }

    #[cfg(feature = "android_15")]
    let descriptor = <android_15::BpServiceManager as android_15::IServiceManager>::descriptor();
    #[cfg(all(feature = "android_14", not(feature = "android_15")))]
    let descriptor = <android_14::BpServiceManager as android_14::IServiceManager>::descriptor();

    let proxy = context.as_proxy().ok_or(StatusCode::BadType)?;
    let mut data = Parcel::new();
    data.write_interface_token(descriptor)?;

    let numbering =
        match proxy.submit_transact(FIRST_CALL_TRANSACTION + ANDROID_15_PROBE_CODE, &data, 0) {
            // Rejected: 14 methods, so this is a pre-r6 build.
            Err(StatusCode::UnknownTransaction) => Android15Numbering::Original,
            // Answered (an in-band exception counts): 15 methods, the r6+ build.
            Ok(_) => Android15Numbering::Shifted,
            // Neither answer: refuse rather than guess (see `android_15`'s docs).
            Err(e) => {
                log::error!("could not probe the Android 15 service-manager protocol: {e:?}");
                return Err(e);
            }
        };
    Ok(*PROBED.get_or_init(|| numbering))
}

/// Refuses a numbering this build lacks, naming the feature; [`android_15`] says why not guess.
#[cfg(all(
    target_os = "android",
    any(
        all(feature = "android_14", not(feature = "android_15")),
        all(feature = "android_15", not(feature = "android_14")),
    )
))]
fn android_15_feature_missing(numbering: Android15Numbering) -> StatusCode {
    static LOGGED: std::sync::Once = std::sync::Once::new();
    let (build, feature) = match numbering {
        Android15Numbering::Original => ("android-15.0.0_r1 through r5", "android_14"),
        Android15Numbering::Shifted => ("android-15.0.0_r6 or later", "android_15"),
    };
    LOGGED.call_once(|| {
        log::error!(
            "this Android 15 device speaks the {build} service-manager protocol, \
             which needs the `{feature}` feature; rsbinder was built without it. \
             The two numberings differ from `checkService` on and cannot be told \
             apart by SDK version, so the service manager is refused rather than \
             addressed with the wrong transaction codes."
        );
    });
    StatusCode::InvalidOperation
}

/// Handle 0 could not be reached: no context manager (no `rsb_hub` on Linux) or no binder driver.
fn service_manager_unreachable(err: StatusCode) {
    static LOGGED: std::sync::Once = std::sync::Once::new();
    LOGGED.call_once(|| {
        log::error!(
            "the service manager (binder handle 0) is unreachable: {err:?}. On Linux, \
             start `rsb_hub` first; lookups fail until it runs."
        );
    });
}

/// An SDK whose service-manager protocol this build has no feature for.
#[cfg(target_os = "android")]
fn sdk_feature_missing(sdk: u32) -> StatusCode {
    static LOGGED: std::sync::Once = std::sync::Once::new();
    let feature = match sdk {
        sdk_versions::ANDROID_10 => Some("android_10"),
        sdk_versions::ANDROID_11 => Some("android_11"),
        sdk_versions::ANDROID_12 | sdk_versions::ANDROID_12L => Some("android_12"),
        sdk_versions::ANDROID_13 => Some("android_13"),
        sdk_versions::ANDROID_14 => Some("android_14"),
        _ => None,
    };
    LOGGED.call_once(|| match feature {
        Some(feature) => log::error!(
            "this device runs Android SDK {sdk}, whose service-manager protocol needs the \
             `{feature}` feature; rsbinder was built without it, so the service manager is \
             refused rather than addressed with the wrong transaction codes"
        ),
        None => log::error!(
            "Android SDK {sdk} is outside the range rsbinder supports (SDK {} through {})",
            sdk_versions::ANDROID_10,
            sdk_versions::ANDROID_17
        ),
    });
    StatusCode::InvalidOperation
}

/// Returns the global ServiceManager instance appropriate for the current Android version.
///
/// The singleton is created on first call and reused afterwards. The correct
/// version-specific implementation is selected from the detected Android SDK
/// version.
///
/// Returns an error instead of panicking when the context object cannot be
/// obtained, the proxy cannot be created, or the SDK version is unsupported.
/// A failed initialization is not cached, so a later call may retry.
///
/// # Panics
///
/// Panics if the kernel-binder [`ProcessState`] has not been initialized with
/// [`ProcessState::init`] or [`ProcessState::init_default`]. Reaching the
/// service manager without kernel binder is a programming error, not a
/// runtime condition, so it fails fast at the first call rather than
/// degrading into a plausible-looking "no such service" answer.
///
/// Every convenience wrapper in this module inherits that, including the ones
/// whose signature cannot report failure — [`is_declared`], [`check_service`],
/// [`wait_for_service`], [`list_services`] and [`get_declared_instances`]. Their
/// `unwrap_or`/`ok()?` covers the *other* failures listed above, not this one.
///
/// [`ProcessState::init`]: crate::ProcessState::init
/// [`ProcessState::init_default`]: crate::ProcessState::init_default
pub fn default() -> Result<Arc<ServiceManager>> {
    static GLOBAL_SM: OnceLock<Arc<ServiceManager>> = OnceLock::new();

    if let Some(sm) = GLOBAL_SM.get() {
        return Ok(sm.clone());
    }

    let process = ProcessState::as_self();
    let context = process
        .context_object()
        .inspect_err(|e| service_manager_unreachable(*e))?;
    #[cfg(target_os = "android")]
    let sdk_version = crate::get_android_sdk_version();

    #[cfg(target_os = "android")]
    let service_manager = {
        macro_rules! create_service_manager {
            ($variant:ident, $module:ident) => {
                ServiceManager::$variant(
                    $module::BpServiceManager::from_binder(context).ok_or(StatusCode::BadType)?,
                )
            };
        }

        match sdk_version {
            // SDK 37: 17.0.0_r1 AIDL and UAPI match 16.0.0_r4, so `android_16` serves it.
            sdk_versions::ANDROID_16 | sdk_versions::ANDROID_17 => {
                create_service_manager!(Android16, android_16)
            }
            #[cfg(feature = "android_14")]
            sdk_versions::ANDROID_14 => create_service_manager!(Android14, android_14),
            // Two numberings share SDK 35 — probe, never guess (see `android_15`).
            #[cfg(any(feature = "android_14", feature = "android_15"))]
            sdk_versions::ANDROID_15 => match check_android_15_numbering(&context)? {
                Android15Numbering::Original => {
                    #[cfg(feature = "android_14")]
                    {
                        create_service_manager!(Android14, android_14)
                    }
                    #[cfg(not(feature = "android_14"))]
                    {
                        return Err(android_15_feature_missing(Android15Numbering::Original));
                    }
                }
                Android15Numbering::Shifted => {
                    #[cfg(feature = "android_15")]
                    {
                        create_service_manager!(Android15, android_15)
                    }
                    #[cfg(not(feature = "android_15"))]
                    {
                        return Err(android_15_feature_missing(Android15Numbering::Shifted));
                    }
                }
            },
            #[cfg(not(any(feature = "android_14", feature = "android_15")))]
            sdk_versions::ANDROID_15 => {
                log::error!(
                    "Android 15 needs the `android_14` (android-15.0.0_r1 through r5) and/or \
                     `android_15` (r6 or later) feature; rsbinder was built with neither"
                );
                return Err(StatusCode::InvalidOperation);
            }
            #[cfg(feature = "android_13")]
            sdk_versions::ANDROID_13 => create_service_manager!(Android13, android_13),
            #[cfg(feature = "android_12")]
            sdk_versions::ANDROID_12 | sdk_versions::ANDROID_12L => {
                create_service_manager!(Android12, android_12)
            }
            #[cfg(feature = "android_11")]
            sdk_versions::ANDROID_11 => create_service_manager!(Android11, android_11),
            #[cfg(feature = "android_10")]
            sdk_versions::ANDROID_10 => create_service_manager!(Android10, android_10),
            _ => return Err(sdk_feature_missing(sdk_version)),
        }
    };

    #[cfg(not(target_os = "android"))]
    let service_manager = ServiceManager::Android16(
        android_16::BpServiceManager::from_binder(context).ok_or(StatusCode::BadType)?,
    );

    // Only success is cached, so a failed init can retry; a racing loser's instance is dropped.
    Ok(GLOBAL_SM.get_or_init(|| Arc::new(service_manager)).clone())
}

/// Hands a callback's `SIBinder` to a pre-16 shim; see module doc "Pre-16 callback forwarding".
#[cfg(all(
    target_os = "android",
    any(
        feature = "android_11",
        feature = "android_12",
        feature = "android_13",
        feature = "android_14",
        feature = "android_15"
    )
))]
struct ForwardCallback(crate::SIBinder);

#[cfg(all(
    target_os = "android",
    any(
        feature = "android_11",
        feature = "android_12",
        feature = "android_13",
        feature = "android_14",
        feature = "android_15"
    )
))]
impl crate::Interface for ForwardCallback {
    fn as_binder(&self) -> crate::SIBinder {
        self.0.clone()
    }
}

/// Wraps a unified callback as the per-version `Strong<dyn android_N::ICallback>` (pre-16 arms).
#[cfg(all(
    target_os = "android",
    any(
        feature = "android_11",
        feature = "android_12",
        feature = "android_13",
        feature = "android_14",
        feature = "android_15",
    )
))]
macro_rules! forward {
    ($modu:ident::$iface:ident, $callback:expr) => {
        crate::Strong::<dyn $modu::$iface>::new(Box::new(ForwardCallback($callback.as_binder())))
    };
}

/// A plain form's answer: the `try_` form's value, or `T::default()` after logging why not.
fn or_default_logged<T: Default>(
    method: &str,
    arg: &dyn std::fmt::Display,
    result: std::result::Result<T, Status>,
) -> T {
    result.unwrap_or_else(|status| {
        log::error!("{method}({arg}): {status}");
        T::default()
    })
}

/// `EX_UNSUPPORTED_OPERATION` (AOSP "no such method") naming the first version with `method`.
#[cfg(all(
    target_os = "android",
    any(
        feature = "android_10",
        feature = "android_11",
        feature = "android_12",
        feature = "android_13",
        feature = "android_14",
        feature = "android_15"
    )
))]
fn unsupported(method: &str, since: u32) -> Status {
    (
        ExceptionCode::UnsupportedOperation,
        format!("{method} requires the Android {since} service-manager protocol or later").as_str(),
    )
        .into()
}

/// Emits `ForwardCallback`'s per-version `IServiceCallback` and `IClientCallback` impls (pre-16).
macro_rules! forward_callback_impls {
    ($modu:ident, $feat:literal) => {
        // Both callbacks are unreachable on the serialize-only path (type doc): error, not panic.
        #[cfg(all(target_os = "android", feature = $feat))]
        impl $modu::IServiceCallback for ForwardCallback {
            fn r#onRegistration(
                &self,
                _name: &str,
                _binder: &crate::SIBinder,
            ) -> crate::BinderResult<()> {
                Err(crate::StatusCode::UnknownTransaction.into())
            }
        }

        #[cfg(all(target_os = "android", feature = $feat))]
        impl $modu::IClientCallback for ForwardCallback {
            fn r#onClients(
                &self,
                _registered: &crate::SIBinder,
                _has_clients: bool,
            ) -> crate::BinderResult<()> {
                Err(crate::StatusCode::UnknownTransaction.into())
            }
        }
    };
}

forward_callback_impls!(android_11, "android_11");
forward_callback_impls!(android_12, "android_12");
forward_callback_impls!(android_13, "android_13");
forward_callback_impls!(android_14, "android_14");
forward_callback_impls!(android_15, "android_15");

impl ServiceManager {
    /// Checks if a service with the given name is available.
    ///
    /// This method is version-agnostic and works across all supported Android versions.
    pub fn check_service(&self, name: &str) -> Option<SIBinder> {
        match self {
            #[cfg(all(target_os = "android", feature = "android_10"))]
            ServiceManager::Android10(sm) => android_10::check_service(sm, name),
            #[cfg(all(target_os = "android", feature = "android_11"))]
            ServiceManager::Android11(sm) => android_11::check_service(sm, name),
            #[cfg(all(target_os = "android", feature = "android_12"))]
            ServiceManager::Android12(sm) => android_12::check_service(sm, name),
            #[cfg(all(target_os = "android", feature = "android_13"))]
            ServiceManager::Android13(sm) => android_13::check_service(sm, name),
            #[cfg(all(target_os = "android", feature = "android_14"))]
            ServiceManager::Android14(sm) => android_14::check_service(sm, name),
            #[cfg(all(target_os = "android", feature = "android_15"))]
            ServiceManager::Android15(sm) => android_15::check_service(sm, name),
            ServiceManager::Android16(sm) => {
                android_16::check_service(sm, name).and_then(|s| s.service)
            }
        }
    }

    /// Resolve a service by name **without blocking** and cast it to the
    /// interface `T` — the `checked_interface_cast(check_service(name))` of AOSP.
    ///
    /// Returns [`StatusCode::NameNotFound`] immediately if the service is not
    /// registered, in contrast to
    /// [`wait_for_interface`](Self::wait_for_interface), which blocks until it
    /// appears.
    pub fn check_interface<T: FromIBinder + ?Sized>(&self, name: &str) -> Result<Strong<T>> {
        match self.check_service(name) {
            Some(binder) => binder.into_interface_checked(),
            None => Err(StatusCode::NameNotFound),
        }
    }

    /// Like [`is_declared`](Self::is_declared), but reports the service
    /// manager's error instead of collapsing it to `false`.
    ///
    /// `rsb_hub` answers a `find`-denied `isDeclared` with `EX_SECURITY`
    /// (AOSP's `servicemanager` does the same through SELinux), and the
    /// swallowing wrapper renders that indistinguishable from "not
    /// declared". Anything that reports *why* — a diagnostic tool, a
    /// health check — needs the status, not the bool.
    pub fn try_is_declared(&self, name: &str) -> std::result::Result<bool, Status> {
        match self {
            #[cfg(all(target_os = "android", feature = "android_10"))]
            ServiceManager::Android10(_) => Err(unsupported("isDeclared", 11)),
            #[cfg(all(target_os = "android", feature = "android_11"))]
            ServiceManager::Android11(sm) => android_11::IServiceManager::isDeclared(sm, name),
            #[cfg(all(target_os = "android", feature = "android_12"))]
            ServiceManager::Android12(sm) => android_12::IServiceManager::isDeclared(sm, name),
            #[cfg(all(target_os = "android", feature = "android_13"))]
            ServiceManager::Android13(sm) => android_13::IServiceManager::isDeclared(sm, name),
            #[cfg(all(target_os = "android", feature = "android_14"))]
            ServiceManager::Android14(sm) => android_14::IServiceManager::isDeclared(sm, name),
            #[cfg(all(target_os = "android", feature = "android_15"))]
            ServiceManager::Android15(sm) => android_15::IServiceManager::isDeclared(sm, name),
            ServiceManager::Android16(sm) => android_16::IServiceManager::isDeclared(sm, name),
        }
    }

    /// Asks the service manager whether `caller`, another process, may
    /// exercise `permission` on the service `name`. AOSP
    /// `IServiceManager::checkServiceAccess`, for a process that calls the
    /// service manager on behalf of others.
    ///
    /// `Ok(true)` is the only answer that grants. A refusal is an `Err`
    /// carrying `EX_SECURITY`, and its message alone says which of three it
    /// is: an argument was empty, this process may not ask (the service
    /// manager first requires the asking process to hold `permission` on
    /// `name` itself), or `caller` does not hold the permission. AOSP's C++
    /// and NDK wrappers turn every error into `false`;
    /// `.unwrap_or(false)` is that behaviour.
    ///
    /// # What answers
    ///
    /// `servicemanager` of `android-16.0.0_r3` and later, and `rsb_hub`. An
    /// Android 16 service manager of `r1` or `r2` does not know the method
    /// and the call fails with [`StatusCode::UnknownTransaction`]; the two
    /// share an SDK version, so the call is how one tells. Earlier protocols
    /// are refused here, with `EX_UNSUPPORTED_OPERATION`.
    ///
    /// `servicemanager` judges `caller.sidName`, an SELinux context, and
    /// refuses an empty one. `rsb_hub` judges `caller.uid` against its
    /// policy; it requires a `sidName` only on a host with SELinux, and does
    /// not judge by it. Neither uses `caller.debugPid` for the answer.
    ///
    /// For [`ServicePermission::List`] the name plays no part in the answer
    /// but must not be empty.
    pub fn try_check_service_access(
        &self,
        caller: &CallerContext,
        name: &str,
        permission: ServicePermission,
    ) -> std::result::Result<bool, Status> {
        match self {
            ServiceManager::Android16(sm) => {
                android_16::IServiceManager::checkServiceAccess(sm, caller, name, permission.wire())
            }
            #[cfg(all(
                target_os = "android",
                any(
                    feature = "android_10",
                    feature = "android_11",
                    feature = "android_12",
                    feature = "android_13",
                    feature = "android_14",
                    feature = "android_15"
                )
            ))]
            _ => Err(unsupported("checkServiceAccess", 16)),
        }
    }

    /// Like [`get_declared_instances`](Self::get_declared_instances), but
    /// reports the service manager's error instead of collapsing it to an
    /// empty list. See [`try_is_declared`](Self::try_is_declared).
    pub fn try_get_declared_instances(
        &self,
        iface: &str,
    ) -> std::result::Result<Vec<String>, Status> {
        match self {
            #[cfg(all(target_os = "android", feature = "android_10"))]
            ServiceManager::Android10(_) => Err(unsupported("getDeclaredInstances", 12)),
            #[cfg(all(target_os = "android", feature = "android_11"))]
            ServiceManager::Android11(_) => Err(unsupported("getDeclaredInstances", 12)),
            #[cfg(all(target_os = "android", feature = "android_12"))]
            ServiceManager::Android12(sm) => {
                android_12::IServiceManager::getDeclaredInstances(sm, iface)
            }
            #[cfg(all(target_os = "android", feature = "android_13"))]
            ServiceManager::Android13(sm) => {
                android_13::IServiceManager::getDeclaredInstances(sm, iface)
            }
            #[cfg(all(target_os = "android", feature = "android_14"))]
            ServiceManager::Android14(sm) => {
                android_14::IServiceManager::getDeclaredInstances(sm, iface)
            }
            #[cfg(all(target_os = "android", feature = "android_15"))]
            ServiceManager::Android15(sm) => {
                android_15::IServiceManager::getDeclaredInstances(sm, iface)
            }
            ServiceManager::Android16(sm) => {
                android_16::IServiceManager::getDeclaredInstances(sm, iface)
            }
        }
    }

    /// Like [`get_connection_info`](Self::get_connection_info), but
    /// reports the service manager's error instead of collapsing it to
    /// `None`. See [`try_is_declared`](Self::try_is_declared).
    ///
    /// Each version generates its own `ConnectionInfo`, so the pre-16 arms
    /// rebuild the unified one field by field — the same shape the
    /// `getServiceDebugInfo` dispatch uses.
    pub fn try_get_connection_info(
        &self,
        name: &str,
    ) -> std::result::Result<Option<ConnectionInfo>, Status> {
        /// Rebuild the unified `ConnectionInfo` from a version's own.
        #[cfg(all(
            target_os = "android",
            any(feature = "android_13", feature = "android_14", feature = "android_15")
        ))]
        macro_rules! unify {
            ($call:expr) => {
                $call.map(|info| {
                    info.map(|info| ConnectionInfo {
                        ipAddress: info.ipAddress,
                        port: info.port,
                    })
                })
            };
        }
        match self {
            #[cfg(all(target_os = "android", feature = "android_10"))]
            ServiceManager::Android10(_) => Err(unsupported("getConnectionInfo", 13)),
            #[cfg(all(target_os = "android", feature = "android_11"))]
            ServiceManager::Android11(_) => Err(unsupported("getConnectionInfo", 13)),
            #[cfg(all(target_os = "android", feature = "android_12"))]
            ServiceManager::Android12(_) => Err(unsupported("getConnectionInfo", 13)),
            #[cfg(all(target_os = "android", feature = "android_13"))]
            ServiceManager::Android13(sm) => {
                unify!(android_13::IServiceManager::getConnectionInfo(sm, name))
            }
            #[cfg(all(target_os = "android", feature = "android_14"))]
            ServiceManager::Android14(sm) => {
                unify!(android_14::IServiceManager::getConnectionInfo(sm, name))
            }
            #[cfg(all(target_os = "android", feature = "android_15"))]
            ServiceManager::Android15(sm) => {
                unify!(android_15::IServiceManager::getConnectionInfo(sm, name))
            }
            ServiceManager::Android16(sm) => {
                android_16::IServiceManager::getConnectionInfo(sm, name)
            }
        }
    }

    /// Like [`list_services`](Self::list_services), but reports the
    /// service manager's error instead of collapsing it to an empty list.
    /// See [`try_is_declared`](Self::try_is_declared).
    pub fn try_list_services(
        &self,
        dump_priority: i32,
    ) -> std::result::Result<Vec<String>, Status> {
        match self {
            #[cfg(all(target_os = "android", feature = "android_10"))]
            ServiceManager::Android10(sm) => {
                // Index enumeration stops at the first gap: a mid-list failure looks like the end.
                Ok(android_10::list_services(sm, dump_priority))
            }
            #[cfg(all(target_os = "android", feature = "android_11"))]
            ServiceManager::Android11(sm) => {
                android_11::IServiceManager::listServices(sm, dump_priority)
            }
            #[cfg(all(target_os = "android", feature = "android_12"))]
            ServiceManager::Android12(sm) => {
                android_12::IServiceManager::listServices(sm, dump_priority)
            }
            #[cfg(all(target_os = "android", feature = "android_13"))]
            ServiceManager::Android13(sm) => {
                android_13::IServiceManager::listServices(sm, dump_priority)
            }
            #[cfg(all(target_os = "android", feature = "android_14"))]
            ServiceManager::Android14(sm) => {
                android_14::IServiceManager::listServices(sm, dump_priority)
            }
            #[cfg(all(target_os = "android", feature = "android_15"))]
            ServiceManager::Android15(sm) => {
                android_15::IServiceManager::listServices(sm, dump_priority)
            }
            ServiceManager::Android16(sm) => {
                android_16::IServiceManager::listServices(sm, dump_priority)
            }
        }
    }

    /// Checks if a service with the given name is declared.
    ///
    /// Not supported on Android 10, where it returns false. Any failure is
    /// logged and returns false; [`try_is_declared`](Self::try_is_declared)
    /// returns it instead.
    pub fn is_declared(&self, name: &str) -> bool {
        or_default_logged("is_declared", &name, self.try_is_declared(name))
    }

    /// Every declared instance of `iface`.
    ///
    /// Requires the Android 12 protocol or later; earlier ones have no
    /// `getDeclaredInstances`, and report none declared.
    pub fn get_declared_instances(&self, iface: &str) -> Vec<String> {
        or_default_logged(
            "get_declared_instances",
            &iface,
            self.try_get_declared_instances(iface),
        )
    }

    /// Connection info declared for `name`, if any.
    ///
    /// Requires the Android 13 protocol or later; earlier ones have no
    /// `getConnectionInfo`, and report none.
    pub fn get_connection_info(&self, name: &str) -> Option<ConnectionInfo> {
        or_default_logged(
            "get_connection_info",
            &name,
            self.try_get_connection_info(name),
        )
    }

    /// Returns a list of all registered services with the specified dump priority.
    ///
    /// This method is version-agnostic and works across all supported Android versions.
    /// On Android 10, uses the iterative wire protocol internally.
    pub fn list_services(&self, dump_priority: i32) -> Vec<String> {
        or_default_logged(
            "list_services",
            &dump_priority,
            self.try_list_services(dump_priority),
        )
    }

    /// Registers a service with the service manager.
    ///
    /// This method is version-agnostic and works across all supported Android
    /// versions. `binder` accepts anything convertible into [`SIBinder`] — a
    /// typed `Strong<dyn IFoo>` goes in directly, no `.as_binder()` needed.
    pub fn add_service(
        &self,
        identifier: &str,
        binder: impl Into<SIBinder>,
    ) -> std::result::Result<(), Status> {
        let binder = binder.into();
        match self {
            #[cfg(all(target_os = "android", feature = "android_10"))]
            ServiceManager::Android10(sm) => android_10::add_service(sm, identifier, binder),
            #[cfg(all(target_os = "android", feature = "android_11"))]
            ServiceManager::Android11(sm) => android_11::add_service(sm, identifier, binder),
            #[cfg(all(target_os = "android", feature = "android_12"))]
            ServiceManager::Android12(sm) => android_12::add_service(sm, identifier, binder),
            #[cfg(all(target_os = "android", feature = "android_13"))]
            ServiceManager::Android13(sm) => android_13::add_service(sm, identifier, binder),
            #[cfg(all(target_os = "android", feature = "android_14"))]
            ServiceManager::Android14(sm) => android_14::add_service(sm, identifier, binder),
            #[cfg(all(target_os = "android", feature = "android_15"))]
            ServiceManager::Android15(sm) => android_15::add_service(sm, identifier, binder),
            ServiceManager::Android16(sm) => android_16::add_service(sm, identifier, binder),
        }
    }

    /// `add_service` + `FLAG_IS_LAZY_SERVICE`: 15 r6+ and 16 (11–14 lack the bit, 10 is refused).
    pub(crate) fn add_lazy_service(
        &self,
        identifier: &str,
        binder: impl Into<SIBinder>,
    ) -> std::result::Result<(), Status> {
        let binder = binder.into();
        match self {
            // Legacy C protocol lacks client callbacks and unregister: refuse before publishing.
            #[cfg(all(target_os = "android", feature = "android_10"))]
            ServiceManager::Android10(_) => Err(unsupported("lazy service registration", 11)),
            #[cfg(all(target_os = "android", feature = "android_11"))]
            ServiceManager::Android11(sm) => android_11::add_service(sm, identifier, binder),
            #[cfg(all(target_os = "android", feature = "android_12"))]
            ServiceManager::Android12(sm) => android_12::add_service(sm, identifier, binder),
            #[cfg(all(target_os = "android", feature = "android_13"))]
            ServiceManager::Android13(sm) => android_13::add_service(sm, identifier, binder),
            #[cfg(all(target_os = "android", feature = "android_14"))]
            ServiceManager::Android14(sm) => android_14::add_service(sm, identifier, binder),
            #[cfg(all(target_os = "android", feature = "android_15"))]
            ServiceManager::Android15(sm) => android_15::add_lazy_service(sm, identifier, binder),
            ServiceManager::Android16(sm) => android_16::add_lazy_service(sm, identifier, binder),
        }
    }

    /// Retrieves debug information about all currently registered services.
    ///
    /// Not supported on Android 10 or Android 11, where it returns
    /// [`StatusCode::UnknownTransaction`]. Any other failure is
    /// [`try_get_service_debug_info`](Self::try_get_service_debug_info)'s
    /// `Status` flattened to a [`StatusCode`].
    pub fn get_service_debug_info(&self) -> Result<Vec<ServiceDebugInfo>> {
        self.try_get_service_debug_info()
            .map_err(|status| match status.exception_code() {
                // "No such method", which the flattening `From<Status>` makes `FailedTransaction`.
                ExceptionCode::UnsupportedOperation => {
                    #[cfg(target_os = "android")]
                    log::error!(
                        "get_service_debug_info: Unsupported Android SDK version: {}",
                        crate::get_android_sdk_version()
                    );
                    StatusCode::UnknownTransaction
                }
                _ => status.into(),
            })
    }

    /// Like [`get_service_debug_info`](Self::get_service_debug_info), but
    /// preserves the service manager's `Status` — message included —
    /// instead of flattening it to a [`StatusCode`].
    ///
    /// A `list`-denied call arrives as `EX_SECURITY` carrying the policy's
    /// own wording; the flattening conversion turns that into an anonymous
    /// `FailedTransaction`, which is not something a diagnostic can report.
    pub fn try_get_service_debug_info(&self) -> std::result::Result<Vec<ServiceDebugInfo>, Status> {
        /// Rebuild the unified `ServiceDebugInfo` from a version's own.
        #[cfg(all(
            target_os = "android",
            any(
                feature = "android_12",
                feature = "android_13",
                feature = "android_14",
                feature = "android_15"
            )
        ))]
        macro_rules! unify {
            ($call:expr) => {
                $call.map(|v| {
                    v.into_iter()
                        .map(|info| ServiceDebugInfo {
                            name: info.name,
                            debugPid: info.debugPid,
                        })
                        .collect()
                })
            };
        }
        match self {
            #[cfg(all(target_os = "android", feature = "android_10"))]
            ServiceManager::Android10(_) => Err(unsupported("getServiceDebugInfo", 12)),
            #[cfg(all(target_os = "android", feature = "android_11"))]
            ServiceManager::Android11(_) => Err(unsupported("getServiceDebugInfo", 12)),
            #[cfg(all(target_os = "android", feature = "android_12"))]
            ServiceManager::Android12(sm) => {
                unify!(android_12::IServiceManager::getServiceDebugInfo(sm))
            }
            #[cfg(all(target_os = "android", feature = "android_13"))]
            ServiceManager::Android13(sm) => {
                unify!(android_13::IServiceManager::getServiceDebugInfo(sm))
            }
            #[cfg(all(target_os = "android", feature = "android_14"))]
            ServiceManager::Android14(sm) => {
                unify!(android_14::IServiceManager::getServiceDebugInfo(sm))
            }
            #[cfg(all(target_os = "android", feature = "android_15"))]
            ServiceManager::Android15(sm) => {
                unify!(android_15::IServiceManager::getServiceDebugInfo(sm))
            }
            ServiceManager::Android16(sm) => android_16::IServiceManager::getServiceDebugInfo(sm),
        }
    }

    /// Registers for notifications when a service becomes available.
    /// AOSP `IServiceManager::registerForNotifications`.
    ///
    /// The service manager's refusal keeps its exception: `EX_SECURITY` for
    /// a name the caller may not find, `EX_ILLEGAL_ARGUMENT` for an invalid
    /// name, `EX_NULL_POINTER` for a null callback. A transport failure is
    /// a [`Status`] carrying its [`StatusCode`].
    ///
    /// Not supported on Android 10: returns `EX_UNSUPPORTED_OPERATION` there.
    pub fn register_for_notifications(
        &self,
        name: &str,
        callback: &crate::Strong<dyn IServiceCallback>,
    ) -> BinderResult<()> {
        match self {
            #[cfg(all(target_os = "android", feature = "android_10"))]
            ServiceManager::Android10(_) => Err(unsupported("registerForNotifications", 11)),
            #[cfg(all(target_os = "android", feature = "android_11"))]
            ServiceManager::Android11(sm) => android_11::IServiceManager::registerForNotifications(
                sm,
                name,
                &forward!(android_11::IServiceCallback, callback),
            ),
            #[cfg(all(target_os = "android", feature = "android_12"))]
            ServiceManager::Android12(sm) => android_12::IServiceManager::registerForNotifications(
                sm,
                name,
                &forward!(android_12::IServiceCallback, callback),
            ),
            #[cfg(all(target_os = "android", feature = "android_13"))]
            ServiceManager::Android13(sm) => android_13::IServiceManager::registerForNotifications(
                sm,
                name,
                &forward!(android_13::IServiceCallback, callback),
            ),
            #[cfg(all(target_os = "android", feature = "android_14"))]
            ServiceManager::Android14(sm) => android_14::IServiceManager::registerForNotifications(
                sm,
                name,
                &forward!(android_14::IServiceCallback, callback),
            ),
            #[cfg(all(target_os = "android", feature = "android_15"))]
            ServiceManager::Android15(sm) => android_15::IServiceManager::registerForNotifications(
                sm,
                name,
                &forward!(android_15::IServiceCallback, callback),
            ),
            ServiceManager::Android16(sm) => {
                android_16::IServiceManager::registerForNotifications(sm, name, callback)
            }
        }
    }

    /// Unregisters from notifications for a service.
    /// AOSP `IServiceManager::unregisterForNotifications`.
    ///
    /// A callback that was not registered for `name` is
    /// `EX_ILLEGAL_STATE`, as in AOSP; other refusals keep their exception
    /// as for [`register_for_notifications`](Self::register_for_notifications).
    ///
    /// Not supported on Android 10: returns `EX_UNSUPPORTED_OPERATION` there.
    pub fn unregister_for_notifications(
        &self,
        name: &str,
        callback: &crate::Strong<dyn IServiceCallback>,
    ) -> BinderResult<()> {
        match self {
            #[cfg(all(target_os = "android", feature = "android_10"))]
            ServiceManager::Android10(_) => Err(unsupported("unregisterForNotifications", 11)),
            #[cfg(all(target_os = "android", feature = "android_11"))]
            ServiceManager::Android11(sm) => android_11::unregister_for_notifications(
                sm,
                name,
                &forward!(android_11::IServiceCallback, callback),
            ),
            #[cfg(all(target_os = "android", feature = "android_12"))]
            ServiceManager::Android12(sm) => android_12::unregister_for_notifications(
                sm,
                name,
                &forward!(android_12::IServiceCallback, callback),
            ),
            #[cfg(all(target_os = "android", feature = "android_13"))]
            ServiceManager::Android13(sm) => android_13::unregister_for_notifications(
                sm,
                name,
                &forward!(android_13::IServiceCallback, callback),
            ),
            #[cfg(all(target_os = "android", feature = "android_14"))]
            ServiceManager::Android14(sm) => android_14::unregister_for_notifications(
                sm,
                name,
                &forward!(android_14::IServiceCallback, callback),
            ),
            #[cfg(all(target_os = "android", feature = "android_15"))]
            ServiceManager::Android15(sm) => android_15::unregister_for_notifications(
                sm,
                name,
                &forward!(android_15::IServiceCallback, callback),
            ),
            ServiceManager::Android16(sm) => {
                android_16::unregister_for_notifications(sm, name, callback)
            }
        }
    }

    /// Registers a callback that fires when the set of clients holding a
    /// reference to `service` changes — the building block for lazy
    /// (on-demand) services. AOSP `IServiceManager::registerClientCallback`.
    ///
    /// `service` is the binder previously handed to [`add_service`](Self::add_service)
    /// (e.g. `my_binder.as_binder()`); `callback` is a `BnClientCallback`.
    ///
    /// The service manager's refusal keeps its exception, as AOSP returns
    /// it: `EX_NULL_POINTER` (null callback), `EX_ILLEGAL_ARGUMENT` (no such
    /// service, or `service` is not the binder registered under `name`),
    /// `EX_UNSUPPORTED_OPERATION` (the caller is not the process that
    /// registered the service), `EX_SECURITY` (the caller may not add `name`).
    ///
    /// Not supported on Android 10: returns `EX_UNSUPPORTED_OPERATION` there.
    pub fn register_client_callback(
        &self,
        name: &str,
        service: &SIBinder,
        callback: &crate::Strong<dyn IClientCallback>,
    ) -> BinderResult<()> {
        match self {
            #[cfg(all(target_os = "android", feature = "android_10"))]
            ServiceManager::Android10(_) => Err(unsupported("registerClientCallback", 11)),
            #[cfg(all(target_os = "android", feature = "android_11"))]
            ServiceManager::Android11(sm) => android_11::IServiceManager::registerClientCallback(
                sm,
                name,
                service,
                &forward!(android_11::IClientCallback, callback),
            ),
            #[cfg(all(target_os = "android", feature = "android_12"))]
            ServiceManager::Android12(sm) => android_12::IServiceManager::registerClientCallback(
                sm,
                name,
                service,
                &forward!(android_12::IClientCallback, callback),
            ),
            #[cfg(all(target_os = "android", feature = "android_13"))]
            ServiceManager::Android13(sm) => android_13::IServiceManager::registerClientCallback(
                sm,
                name,
                service,
                &forward!(android_13::IClientCallback, callback),
            ),
            #[cfg(all(target_os = "android", feature = "android_14"))]
            ServiceManager::Android14(sm) => android_14::IServiceManager::registerClientCallback(
                sm,
                name,
                service,
                &forward!(android_14::IClientCallback, callback),
            ),
            #[cfg(all(target_os = "android", feature = "android_15"))]
            ServiceManager::Android15(sm) => android_15::IServiceManager::registerClientCallback(
                sm,
                name,
                service,
                &forward!(android_15::IClientCallback, callback),
            ),
            ServiceManager::Android16(sm) => {
                android_16::IServiceManager::registerClientCallback(sm, name, service, callback)
            }
        }
    }

    /// Attempts to unregister a service previously added with
    /// [`add_service`](Self::add_service); the service manager honors it only
    /// if no clients currently hold a reference. AOSP
    /// `IServiceManager::tryUnregisterService`.
    ///
    /// The service manager's refusal keeps its exception: `EX_ILLEGAL_STATE`
    /// for a name not registered, another binder under the name, or a
    /// client that holds or is about to hold the service (the last two can
    /// pass on a later attempt; only the message tells them apart, as in
    /// AOSP), `EX_UNSUPPORTED_OPERATION` when the caller is not the
    /// registering process, `EX_SECURITY` when the caller may not add `name`.
    ///
    /// Not supported on Android 10: returns `EX_UNSUPPORTED_OPERATION` there.
    pub fn try_unregister_service(&self, name: &str, service: &SIBinder) -> BinderResult<()> {
        match self {
            #[cfg(all(target_os = "android", feature = "android_10"))]
            ServiceManager::Android10(_) => Err(unsupported("tryUnregisterService", 11)),
            #[cfg(all(target_os = "android", feature = "android_11"))]
            ServiceManager::Android11(sm) => {
                android_11::IServiceManager::tryUnregisterService(sm, name, service)
            }
            #[cfg(all(target_os = "android", feature = "android_12"))]
            ServiceManager::Android12(sm) => {
                android_12::IServiceManager::tryUnregisterService(sm, name, service)
            }
            #[cfg(all(target_os = "android", feature = "android_13"))]
            ServiceManager::Android13(sm) => {
                android_13::IServiceManager::tryUnregisterService(sm, name, service)
            }
            #[cfg(all(target_os = "android", feature = "android_14"))]
            ServiceManager::Android14(sm) => {
                android_14::IServiceManager::tryUnregisterService(sm, name, service)
            }
            #[cfg(all(target_os = "android", feature = "android_15"))]
            ServiceManager::Android15(sm) => {
                android_15::IServiceManager::tryUnregisterService(sm, name, service)
            }
            ServiceManager::Android16(sm) => {
                android_16::IServiceManager::tryUnregisterService(sm, name, service)
            }
        }
    }

    /// Error-preserving, non-blocking lookup: `Ok(Some)` found, `Ok(None)` not
    /// registered, `Err` on a transport/SM failure — the distinction that
    /// [`check_service`](Self::check_service) collapses to `None`. Reach for
    /// this when you must tell "the service isn't there" apart from "the
    /// service manager is unreachable" (e.g. to fail fast instead of retrying).
    ///
    /// This is the `getService` wire call, so unlike `check_service` it lets
    /// the service manager start an unregistered lazy service — except on
    /// Android 15 r6+, where `check_service` is carried by `getService` too
    /// (see the module doc).
    ///
    /// It is also what [`wait_for_service`](Self::wait_for_service) uses to give
    /// up on a dead service manager instead of looping forever (AOSP
    /// `realGetService`). The Android 10 legacy C SM cannot tell not-found from
    /// a transport error, so its arm reports any failure as `Ok(None)` and never
    /// `Err`.
    ///
    /// The error is the service manager's [`Status`], as for the other
    /// service-manager calls in this module: a refusal keeps its exception
    /// (`EX_SECURITY` for a name the caller may not find), a transport
    /// failure carries its [`StatusCode`] (`status.transaction_error()`).
    pub fn try_get_service(&self, name: &str) -> BinderResult<Option<SIBinder>> {
        match self {
            #[cfg(all(target_os = "android", feature = "android_10"))]
            ServiceManager::Android10(sm) => android_10::try_get_service(sm, name),
            #[cfg(all(target_os = "android", feature = "android_11"))]
            ServiceManager::Android11(sm) => android_11::try_get_service(sm, name),
            #[cfg(all(target_os = "android", feature = "android_12"))]
            ServiceManager::Android12(sm) => android_12::try_get_service(sm, name),
            #[cfg(all(target_os = "android", feature = "android_13"))]
            ServiceManager::Android13(sm) => android_13::try_get_service(sm, name),
            #[cfg(all(target_os = "android", feature = "android_14"))]
            ServiceManager::Android14(sm) => android_14::try_get_service(sm, name),
            #[cfg(all(target_os = "android", feature = "android_15"))]
            ServiceManager::Android15(sm) => android_15::try_get_service(sm, name),
            ServiceManager::Android16(sm) => {
                Ok(android_16::try_get_service(sm, name)?.and_then(|s| s.service))
            }
        }
    }

    /// Interface-typed [`try_get_service`](Self::try_get_service): a
    /// non-blocking lookup that preserves the not-found vs. SM-unreachable
    /// distinction and casts the result to `T`.
    ///
    /// `Ok(Some(strong))` found and cast, `Ok(None)` not registered, `Err` on a
    /// transport/SM failure, a descriptor mismatch, *or* a failure of the
    /// service's own descriptor query (such as [`StatusCode::DeadObject`]).
    /// A name registered under the wrong interface stays distinguishable from
    /// an unreachable service manager: the former is exactly
    /// [`StatusCode::BadType`], the latter a transport code (the lookup never
    /// yields `BadType` itself). Contrast
    /// [`check_interface`](Self::check_interface), which folds not-found into
    /// `Err(NameNotFound)`, and [`wait_for_interface`](Self::wait_for_interface),
    /// which blocks until the service appears.
    ///
    /// The error is a [`Status`] as for [`try_get_service`](Self::try_get_service);
    /// a cast or descriptor-query failure is a `Status` carrying its
    /// [`StatusCode`].
    pub fn try_get_interface<T: FromIBinder + ?Sized>(
        &self,
        name: &str,
    ) -> BinderResult<Option<Strong<T>>> {
        match self.try_get_service(name)? {
            Some(binder) => Ok(Some(binder.into_interface_checked()?)),
            None => Ok(None),
        }
    }

    /// Block until the service named `name` is registered, then return it —
    /// the event-driven equivalent of AOSP
    /// `IServiceManager::waitForService`
    /// (`frameworks/native/libs/binder/IServiceManager.cpp`).
    ///
    /// A single `getService` fast path is tried first. If the service is
    /// absent, an [`IServiceCallback`] is registered and this thread blocks on
    /// a condition variable until the service manager fires `onRegistration` —
    /// the SM fires it immediately when the service is already present, so the
    /// register-after-miss race is covered. Each second the wait also re-polls
    /// `getService`, mirroring AOSP's per-tick `realGetService` retry for lazy
    /// services.
    ///
    /// The wait is **unbounded** on every supported version (matching AOSP's
    /// `while(true)`): it returns when the service appears, or `None` when the
    /// service manager itself is unreachable — a transport error on the lookup,
    /// mirroring AOSP's `realGetService`-error → `nullptr`. It also returns
    /// `None` when the service manager refuses `registerForNotifications` for
    /// `name` (an invalid service name, or an SELinux `find` denial), as AOSP
    /// does: such a name could never be delivered, so waiting would not end.
    ///
    /// # Thread pool: event-driven vs. polling
    ///
    /// `onRegistration` arrives as an inbound transaction, so it is delivered
    /// promptly only when a binder worker thread is reading commands — call
    /// [`crate::ProcessState::start_thread_pool`] for that. Without a thread
    /// pool this does **not** deadlock: the 1-second condvar timeout re-polls
    /// the service on the calling thread each tick, so it degrades to ~1s
    /// polling and still resolves within ~1s of registration. AOSP
    /// `waitForService` behaves identically — the per-tick re-poll and its
    /// "no guaranteed threads" warning are about *efficiency*, not correctness.
    ///
    /// # Android 10
    ///
    /// The legacy C service manager has no registration notifications, so the
    /// event path is unavailable and the wait is the per-second re-poll alone,
    /// with the same "still waiting" warnings. The contract is the same
    /// (unbounded until the service appears), except that the legacy protocol
    /// cannot distinguish "not registered" from a transport error, so the wait
    /// does not give up early there — it keeps polling. The per-second pause
    /// is the same condvar wait, so a dropped `wait_for_interface_async`
    /// future releases its blocking-pool thread at once there too.
    ///
    /// # Cancellation
    ///
    /// `crate::wait_for_interface_async` (plan 11-1 §3.1), called off a
    /// transaction, runs this wait on the blocking pool with a caller-owned
    /// waiter state and cancels it from its guard's `Drop` when the future is
    /// dropped. Called while handling a transaction it runs the wait inline on
    /// the handler's thread, where nothing drops the future until the wait
    /// ends, so that wait is never cancelled. `onRegistration` and
    /// the cancel signal wake the same condition variable, so the wait has
    /// one blocking point and the cancel latency is the notify, not the 1 s
    /// tick: the thread leaves and unregisters its callback at once.
    /// Cancellation is checked before registering too, so a future dropped
    /// during the fast path never registers a callback, and a cancel issued
    /// before the thread blocks stays set, so that wait also gives up.
    pub fn wait_for_service(&self, name: &str) -> Option<SIBinder> {
        self.wait_within(name, None)
            .map_err(|end| end.log(name))
            .ok()
    }

    /// The wait with a state of its own, which nothing cancels; no `timeout` is AOSP's `while(true)`.
    fn wait_within(
        &self,
        name: &str,
        timeout: Option<std::time::Duration>,
    ) -> std::result::Result<SIBinder, WaitEnd> {
        let deadline = timeout.and_then(|timeout| std::time::Instant::now().checked_add(timeout));
        self.wait_for_service_cancellable(name, Arc::new(WaiterState::default()), deadline)
    }

    /// [`wait_for_service`](Self::wait_for_service) that gives up after
    /// `timeout`.
    ///
    /// The wait is the same one (the `getService` fast path, the
    /// `onRegistration` callback, the per-second re-poll), and it ends at the
    /// first of: `name` registered, `timeout` passed, or a failure. Where
    /// `wait_for_service` logs a failure and returns `None`, this returns it:
    ///
    /// - [`StatusCode::TimedOut`] once `timeout` passes. The callback is
    ///   unregistered before this returns. `Duration::ZERO` makes the one
    ///   `getService` lookup and registers nothing; a `timeout` too long for
    ///   an [`Instant`](std::time::Instant) does not bound the wait.
    /// - The service manager's `Status` when it refuses
    ///   `registerForNotifications` for `name`: `EX_SECURITY` for an SELinux
    ///   `find` denial, `EX_ILLEGAL_ARGUMENT` for an invalid name.
    /// - The status of the lookup when the service manager is unreachable.
    ///   On Android 10 a failed lookup does not end the wait (see
    ///   `wait_for_service`), so there only the timeout does.
    ///
    /// AOSP's `waitForService` has no timeout; this one is rsbinder's. An
    /// async caller bounds [`crate::wait_for_interface_async`] with its
    /// runtime's timer instead, since dropping that future cancels the wait.
    pub fn wait_for_service_timeout(
        &self,
        name: &str,
        timeout: std::time::Duration,
    ) -> std::result::Result<SIBinder, Status> {
        self.wait_within(name, Some(timeout))
            .map_err(WaitEnd::into_status)
    }

    /// Calls `on_registered` with each binder registered under `name` until the guard drops.
    pub(crate) fn watch_borrowed(
        &self,
        name: &str,
        on_registered: impl Fn(SIBinder) + Send + Sync + 'static,
    ) -> std::result::Result<WatchGuard<&Self>, Status> {
        WatchGuard::register(self, name, on_registered)
    }

    /// `wait_for_service` that `state.cancel()` ends at once (its rustdoc "Cancellation"), and
    /// `deadline`, when there is one, ends with `TimedOut`.
    pub(crate) fn wait_for_service_cancellable(
        &self,
        name: &str,
        state: Arc<WaiterState>,
        deadline: Option<std::time::Instant>,
    ) -> std::result::Result<SIBinder, WaitEnd> {
        const TICK: std::time::Duration = std::time::Duration::from_secs(1);
        let passed = || deadline.is_some_and(|at| std::time::Instant::now() >= at);
        // Fast path; a transport error means SM unreachable (AOSP `realGetService` → nullptr).
        if let Some(binder) = self.try_get_service(name).map_err(WaitEnd::lookup)? {
            return Ok(binder);
        }

        // Cancelled during the fast path: leave the service manager's callback list untouched.
        if state.is_cancelled() {
            return Err(WaitEnd::Cancelled);
        }
        // A zero timeout is the one lookup, with nothing registered either.
        if passed() {
            return Err(WaitEnd::TimedOut);
        }

        let woken = Arc::clone(&state);
        // Held to the end: every exit unregisters, a panic's too.
        let _watch = match self.watch_borrowed(name, move |binder| woken.deliver(binder)) {
            Ok(watch) => Some(watch),
            // No registration notices on the legacy C protocol: the loop's re-polls find it.
            #[cfg(all(target_os = "android", feature = "android_10"))]
            Err(_) if matches!(self, ServiceManager::Android10(_)) => None,
            // AOSP `waitForService`: a refused registration (bad name, SELinux) ends the wait.
            Err(status) => return Err(WaitEnd::from_registration(status)),
        };

        let mut waited_secs: u64 = 0;
        loop {
            let tick = deadline.map_or(TICK, |at| {
                at.saturating_duration_since(std::time::Instant::now())
                    .min(TICK)
            });
            {
                let guard = state.inner.lock().unwrap_or_else(|e| e.into_inner());
                let (guard, _) = state
                    .cv
                    .wait_timeout_while(guard, tick, |st| st.binder.is_none() && !st.cancelled)
                    .unwrap_or_else(|e| e.into_inner());
                if let Some(binder) = guard.binder.as_ref() {
                    return Ok(binder.clone());
                }
                // The caller gave up. `_watch` unregisters on the way out.
                if guard.cancelled {
                    return Err(WaitEnd::Cancelled);
                }
            }
            // Every ~10s: a missing service stays visible without flooding the log.
            if waited_secs % 10 == 0 {
                log::warn!("wait_for_service: still waiting for {name} ({waited_secs}s)...");
            }
            waited_secs += 1;
            // Lazy-service race: re-poll each tick (AOSP `realGetService`); stop if SM is gone.
            if let Some(binder) = self.try_get_service(name).map_err(WaitEnd::lookup)? {
                return Ok(binder);
            }
            if passed() {
                return Err(WaitEnd::TimedOut);
            }
        }
    }

    /// Interface-typed [`wait_for_service`](Self::wait_for_service): block
    /// until `name` is registered, then cast it to `T`. The event-driven
    /// equivalent of AOSP `waitForService` + `checked_interface_cast` (the binding's
    /// `wait_for_interface`). Returns [`StatusCode::NameNotFound`] only when
    /// the wait gives up — see [`wait_for_service`](Self::wait_for_service).
    pub fn wait_for_interface<T: FromIBinder + ?Sized>(&self, name: &str) -> Result<Strong<T>> {
        match self.wait_for_service(name) {
            Some(binder) => binder.into_interface_checked(),
            None => Err(StatusCode::NameNotFound),
        }
    }

    /// Interface-typed [`wait_for_service_timeout`](Self::wait_for_service_timeout):
    /// wait up to `timeout` for `name`, then cast it to `T`.
    ///
    /// Returns [`StatusCode::TimedOut`] once `timeout` passes,
    /// [`StatusCode::PermissionDenied`] or [`StatusCode::BadValue`] when the
    /// service manager refuses to watch `name` (`EX_SECURITY`,
    /// `EX_ILLEGAL_ARGUMENT`), the lookup's code when it is unreachable, and
    /// [`StatusCode::BadType`] when the binder is not a `T`.
    pub fn wait_for_interface_timeout<T: FromIBinder + ?Sized>(
        &self,
        name: &str,
        timeout: std::time::Duration,
    ) -> Result<Strong<T>> {
        self.wait_within(name, Some(timeout))
            .map_err(WaitEnd::into_code)?
            .into_interface_checked()
    }
}

/// Why [`ServiceManager::wait_for_service_cancellable`] returned without a binder.
#[derive(Debug)]
pub(crate) enum WaitEnd {
    /// A lookup or registration failed in a way waiting again can fix (plan 10-10b §3.10).
    Transient(StatusCode),
    /// The service manager refused `registerForNotifications` (bad name, SELinux `find`).
    Refused(Status),
    Cancelled,
    /// The deadline of `wait_for_service_timeout` passed.
    TimedOut,
}

impl WaitEnd {
    /// Every failed lookup is `Transient`: it ends the wait, as AOSP `realGetService`'s error does.
    pub(crate) fn lookup(status: Status) -> Self {
        WaitEnd::Transient(status.into())
    }

    /// Only `EX_SECURITY` and `EX_ILLEGAL_ARGUMENT` repeat on retry (plan 10-10b §3.10).
    pub(crate) fn from_registration(status: Status) -> Self {
        match status.exception_code() {
            ExceptionCode::Security | ExceptionCode::IllegalArgument => WaitEnd::Refused(status),
            _ => WaitEnd::Transient(status.into()),
        }
    }

    /// The public waits' give-up: log why, as `wait_for_service` always has.
    pub(crate) fn log(self, name: &str) {
        match self {
            WaitEnd::Transient(code) => {
                log::warn!("wait_for_service: lookup for {name} failed ({code:?})")
            }
            WaitEnd::Refused(status) => {
                log::warn!("wait_for_service: registerForNotifications({name}) failed ({status})")
            }
            WaitEnd::Cancelled | WaitEnd::TimedOut => {}
        }
    }

    /// What `wait_for_service_timeout` returns; its waiter state is never cancelled.
    pub(crate) fn into_status(self) -> Status {
        match self {
            WaitEnd::Transient(code) => code.into(),
            WaitEnd::Refused(status) => status,
            WaitEnd::Cancelled | WaitEnd::TimedOut => StatusCode::TimedOut.into(),
        }
    }

    /// What `wait_for_interface_timeout` returns; the refusal keeps its kind as a code.
    pub(crate) fn into_code(self) -> StatusCode {
        match self {
            WaitEnd::Transient(code) => code,
            WaitEnd::Refused(status) => Self::refused_code(&status),
            WaitEnd::Cancelled | WaitEnd::TimedOut => StatusCode::TimedOut,
        }
    }

    /// `StatusCode::from` would fold both refusals into `FailedTransaction`.
    pub(crate) fn refused_code(status: &Status) -> StatusCode {
        match status.exception_code() {
            ExceptionCode::Security => StatusCode::PermissionDenied,
            _ => StatusCode::BadValue,
        }
    }
}

/// Shared by the watch's closure (`deliver`), the blocked waiter and `cancel`: one `cv` for
/// both wake-ups.
#[derive(Default)]
pub(crate) struct WaiterState {
    inner: std::sync::Mutex<WaiterInner>,
    cv: std::sync::Condvar,
}

/// The `cv`-protected half of [`WaiterState`]: the awaited binder and the give-up flag.
#[derive(Default)]
struct WaiterInner {
    binder: Option<SIBinder>,
    cancelled: bool,
}

impl WaiterState {
    /// Ends the wait with `Cancelled` (idempotent, sticky): the async drop guard, a closing helper.
    pub(crate) fn cancel(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.cancelled = true;
        drop(guard);
        self.cv.notify_one();
    }

    fn is_cancelled(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cancelled
    }

    /// Wakes the wait with `binder`; AOSP `waitForService`'s local `Waiter::onRegistration`.
    fn deliver(&self, binder: SIBinder) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.binder = Some(binder);
        drop(guard);
        // One waiter per state (its `wait_for_service` call), as AOSP's `mCv.notify_one()`.
        self.cv.notify_one();
    }
}

/// The `IServiceCallback` of one [`WatchGuard`]: hands each registered binder to its closure.
struct OnRegistration(Box<dyn Fn(SIBinder) + Send + Sync>);

impl Interface for OnRegistration {}

impl IServiceCallback for OnRegistration {
    fn onRegistration(&self, _name: &str, service: &SIBinder) -> crate::status::BinderResult<()> {
        (self.0)(service.clone());
        Ok(())
    }
}

/// A registration callback that drop unregisters, as AOSP `waitForService`'s `Defer unregister`.
pub(crate) struct WatchGuard<S: Borrow<ServiceManager>> {
    sm: S,
    name: String,
    callback: Strong<dyn IServiceCallback>,
}

impl<S: Borrow<ServiceManager>> WatchGuard<S> {
    fn register(
        sm: S,
        name: &str,
        on_registered: impl Fn(SIBinder) + Send + Sync + 'static,
    ) -> std::result::Result<Self, Status> {
        let callback = BnServiceCallback::new_binder(OnRegistration(Box::new(on_registered)));
        sm.borrow().register_for_notifications(name, &callback)?;
        Ok(Self {
            sm,
            name: name.to_owned(),
            callback,
        })
    }
}

impl<S: Borrow<ServiceManager>> Drop for WatchGuard<S> {
    fn drop(&mut self) {
        // A failure leaves a callback whose calls nothing waits for; nothing else to do.
        let _ = self
            .sm
            .borrow()
            .unregister_for_notifications(&self.name, &self.callback);
    }
}

/// A registration callback on a service manager, from [`watch`] or [`ServiceManager::watch`].
///
/// Dropping it unregisters the callback (`unregisterForNotifications`) on
/// the service manager it was registered with. A failed unregister is not
/// reported: the service manager then keeps a callback whose calls reach a
/// closure nobody holds a watch for, and drops it when this process ends.
#[must_use = "dropping the watch unregisters its callback at once"]
pub struct ServiceWatch(WatchGuard<Arc<ServiceManager>>);

impl std::fmt::Debug for ServiceWatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServiceWatch")
            .field("name", &self.0.name)
            .finish_non_exhaustive()
    }
}

// --- Convenience functions over the default ServiceManager instance ---------

/// Convenience function to list services from the default ServiceManager.
///
/// This is equivalent to `default().list_services(dump_priority)`.
///
/// Panics on an uninitialized `ProcessState` — see [`default`]'s `# Panics`.
#[inline]
pub fn list_services(dump_priority: i32) -> Vec<String> {
    // An unavailable ServiceManager yields an empty list.
    default()
        .map(|sm| sm.list_services(dump_priority))
        .unwrap_or_default()
}

/// Convenience function to register for notifications from the default ServiceManager.
///
/// This is equivalent to `default().register_for_notifications(name, callback)`.
#[inline]
pub fn register_for_notifications(
    name: &str,
    callback: &crate::Strong<dyn IServiceCallback>,
) -> BinderResult<()> {
    default()?.register_for_notifications(name, callback)
}

/// Convenience function to unregister from notifications from the default ServiceManager.
///
/// This is equivalent to `default().unregister_for_notifications(name, callback)`.
#[inline]
pub fn unregister_for_notifications(
    name: &str,
    callback: &crate::Strong<dyn IServiceCallback>,
) -> BinderResult<()> {
    default()?.unregister_for_notifications(name, callback)
}

/// Calls `on_registered` with the binder each time the default service
/// manager registers a service under `name`, until the returned
/// [`ServiceWatch`] is dropped.
///
/// This is [`register_for_notifications`] with a closure for the callback
/// and the matching [`unregister_for_notifications`] in the guard's `Drop`,
/// the pairing AOSP `waitForService` keeps with its `Defer`. A name already
/// registered is reported at once, as the service manager does for every
/// registration. The closure runs on a binder thread, so it hears nothing
/// without the thread pool ([`ProcessState::start_thread_pool`]); a panic
/// in it is caught and logged like any other transaction handler's.
///
/// The service manager's refusal keeps its exception, as for
/// [`ServiceManager::register_for_notifications`]: `EX_SECURITY` for a name
/// the caller may not find, `EX_ILLEGAL_ARGUMENT` for an invalid name, and
/// `EX_UNSUPPORTED_OPERATION` on Android 10, whose service manager has no
/// registration notices. A service manager that cannot be reached is a
/// [`Status`] carrying [`default`]'s [`StatusCode`].
///
/// Panics on an uninitialized `ProcessState` — see [`default`]'s `# Panics`.
pub fn watch(
    name: &str,
    on_registered: impl Fn(SIBinder) + Send + Sync + 'static,
) -> std::result::Result<ServiceWatch, Status> {
    default()?.watch(name, on_registered)
}

impl ServiceManager {
    /// [`watch`] on this service manager: `on_registered` is called with the
    /// binder each time a service is registered under `name`, until the
    /// returned [`ServiceWatch`] is dropped, which unregisters it here.
    pub fn watch(
        self: &Arc<Self>,
        name: &str,
        on_registered: impl Fn(SIBinder) + Send + Sync + 'static,
    ) -> std::result::Result<ServiceWatch, Status> {
        Ok(ServiceWatch(WatchGuard::register(
            Arc::clone(self),
            name,
            on_registered,
        )?))
    }
}

/// Convenience function to register a client-presence callback on the default
/// ServiceManager.
///
/// Equivalent to `default().register_client_callback(name, service, callback)`.
/// See [`ServiceManager::register_client_callback`].
#[inline]
pub fn register_client_callback(
    name: &str,
    service: &SIBinder,
    callback: &crate::Strong<dyn IClientCallback>,
) -> BinderResult<()> {
    default()?.register_client_callback(name, service, callback)
}

/// Convenience function to attempt unregistering a service from the default
/// ServiceManager.
///
/// Equivalent to `default().try_unregister_service(name, service)`.
/// See [`ServiceManager::try_unregister_service`].
#[inline]
pub fn try_unregister_service(name: &str, service: &SIBinder) -> BinderResult<()> {
    default()?.try_unregister_service(name, service)
}

/// Convenience function to add a service to the default ServiceManager.
///
/// This is equivalent to `default().add_service(identifier, binder)`. `binder`
/// accepts anything convertible into [`SIBinder`], so a typed
/// `Strong<dyn IFoo>` can be passed directly without `.as_binder()`.
#[inline]
pub fn add_service(
    identifier: &str,
    binder: impl Into<SIBinder>,
) -> std::result::Result<(), Status> {
    // `?` converts a StatusCode init failure into Status via From<StatusCode>.
    default()?.add_service(identifier, binder)
}

/// [`ServiceManager::add_lazy_service`] on the default service manager.
pub(crate) fn add_lazy_service(
    identifier: &str,
    binder: impl Into<SIBinder>,
) -> std::result::Result<(), Status> {
    default()?.add_lazy_service(identifier, binder)
}

/// Convenience function to wait for a service from the default
/// ServiceManager.
///
/// Equivalent to `default().wait_for_service(name)`; returns `None` if the
/// default service manager is unavailable. The event-driven replacement for
/// hand-rolled client retry loops — see
/// [`ServiceManager::wait_for_service`] for the blocking and thread-pool
/// contract.
///
/// Panics on an uninitialized `ProcessState` — see [`default`]'s `# Panics`.
#[inline]
pub fn wait_for_service(name: &str) -> Option<SIBinder> {
    default().ok()?.wait_for_service(name)
}

/// Convenience function to wait for an interface from the default
/// ServiceManager.
///
/// Equivalent to `default().wait_for_interface(name)` — the event-driven,
/// AOSP `waitForService`-style alternative to polling around
/// [`try_get_interface`]. See [`ServiceManager::wait_for_service`].
#[inline]
pub fn wait_for_interface<T: FromIBinder + ?Sized>(name: &str) -> Result<Strong<T>> {
    default()?.wait_for_interface(name)
}

/// Convenience function to wait up to `timeout` for a service from the
/// default ServiceManager.
///
/// Equivalent to `default()?.wait_for_service_timeout(name, timeout)`; see
/// [`ServiceManager::wait_for_service_timeout`].
///
/// Panics on an uninitialized `ProcessState` — see [`default`]'s `# Panics`.
#[inline]
pub fn wait_for_service_timeout(
    name: &str,
    timeout: std::time::Duration,
) -> std::result::Result<SIBinder, Status> {
    default()?.wait_for_service_timeout(name, timeout)
}

/// Convenience function to wait up to `timeout` for an interface from the
/// default ServiceManager.
///
/// Equivalent to `default()?.wait_for_interface_timeout(name, timeout)`; see
/// [`ServiceManager::wait_for_interface_timeout`].
///
/// Panics on an uninitialized `ProcessState` — see [`default`]'s `# Panics`.
#[inline]
pub fn wait_for_interface_timeout<T: FromIBinder + ?Sized>(
    name: &str,
    timeout: std::time::Duration,
) -> Result<Strong<T>> {
    default()?.wait_for_interface_timeout(name, timeout)
}

/// Convenience function to check if a service is available from the default ServiceManager.
///
/// This is equivalent to `default().check_service(name)`.
///
/// Panics on an uninitialized `ProcessState` — see [`default`]'s `# Panics`.
#[inline]
pub fn check_service(name: &str) -> Option<SIBinder> {
    default().ok()?.check_service(name)
}

/// Convenience function to resolve an interface **without blocking** from the
/// default ServiceManager.
///
/// Equivalent to `default().check_interface(name)` — the immediate,
/// non-blocking counterpart to [`wait_for_interface`]. Returns
/// [`StatusCode::NameNotFound`] at once if the service is not registered.
#[inline]
pub fn check_interface<T: FromIBinder + ?Sized>(name: &str) -> Result<Strong<T>> {
    default()?.check_interface(name)
}

/// Convenience function for an error-preserving, non-blocking lookup from the
/// default ServiceManager.
///
/// Equivalent to `default().try_get_service(name)`, except a ServiceManager
/// that cannot be reached at all surfaces as `Err` rather than `Ok(None)`. Use
/// this (over [`check_service`]) when you must distinguish "service not
/// registered" (`Ok(None)`) from "service manager unreachable" (`Err`). See
/// [`ServiceManager::try_get_service`].
#[inline]
pub fn try_get_service(name: &str) -> BinderResult<Option<SIBinder>> {
    default()?.try_get_service(name)
}

/// Convenience function for an error-preserving, non-blocking interface lookup
/// from the default ServiceManager.
///
/// Equivalent to `default().try_get_interface(name)`. `Ok(Some)` found and
/// cast, `Ok(None)` not registered, `Err` on a transport/SM failure, a
/// descriptor mismatch or a failure of the service's own descriptor query.
/// See [`ServiceManager::try_get_interface`].
#[inline]
pub fn try_get_interface<T: FromIBinder + ?Sized>(name: &str) -> BinderResult<Option<Strong<T>>> {
    default()?.try_get_interface(name)
}

/// Convenience function to check if a service is declared from the default ServiceManager.
///
/// This is equivalent to `default().is_declared(name)`.
///
/// Panics on an uninitialized `ProcessState` — see [`default`]'s `# Panics`.
/// `false` also covers an unreachable or refusing service manager; use
/// [`try_is_declared`] to tell those apart.
#[inline]
pub fn is_declared(name: &str) -> bool {
    default().map(|sm| sm.is_declared(name)).unwrap_or(false)
}

/// Convenience function for [`ServiceManager::try_is_declared`] — the
/// error-preserving counterpart to [`is_declared`].
#[inline]
pub fn try_is_declared(name: &str) -> std::result::Result<bool, Status> {
    default()?.try_is_declared(name)
}

/// Convenience function for [`ServiceManager::try_check_service_access`].
#[inline]
pub fn try_check_service_access(
    caller: &CallerContext,
    name: &str,
    permission: ServicePermission,
) -> std::result::Result<bool, Status> {
    default()?.try_check_service_access(caller, name, permission)
}

/// Convenience function for [`ServiceManager::get_declared_instances`].
///
/// Panics on an uninitialized `ProcessState` — see [`default`]'s `# Panics`.
#[inline]
pub fn get_declared_instances(iface: &str) -> Vec<String> {
    default()
        .map(|sm| sm.get_declared_instances(iface))
        .unwrap_or_default()
}

/// Convenience function for [`ServiceManager::try_get_declared_instances`] —
/// the error-preserving counterpart to [`get_declared_instances`].
#[inline]
pub fn try_get_declared_instances(iface: &str) -> std::result::Result<Vec<String>, Status> {
    default()?.try_get_declared_instances(iface)
}

/// Convenience function for [`ServiceManager::get_connection_info`].
#[inline]
pub fn get_connection_info(name: &str) -> Option<ConnectionInfo> {
    default().ok().and_then(|sm| sm.get_connection_info(name))
}

/// Convenience function for [`ServiceManager::try_get_connection_info`] —
/// the error-preserving counterpart to [`get_connection_info`].
#[inline]
pub fn try_get_connection_info(name: &str) -> std::result::Result<Option<ConnectionInfo>, Status> {
    default()?.try_get_connection_info(name)
}

/// Convenience function for [`ServiceManager::try_list_services`] — the
/// error-preserving counterpart to [`list_services`]. A denied `list` and
/// an empty registry are the same answer through [`list_services`]; they
/// are `Err` and `Ok(vec![])` here.
#[inline]
pub fn try_list_services(dump_priority: i32) -> std::result::Result<Vec<String>, Status> {
    default()?.try_list_services(dump_priority)
}

/// Convenience function for [`ServiceManager::try_get_service_debug_info`] —
/// the `Status`-preserving counterpart to [`get_service_debug_info`].
#[inline]
pub fn try_get_service_debug_info() -> std::result::Result<Vec<ServiceDebugInfo>, Status> {
    default()?.try_get_service_debug_info()
}

/// Convenience function to get debug information about all services from the default ServiceManager.
///
/// This is equivalent to `default().get_service_debug_info()`.
/// Note that this feature may not be available on all Android versions.
#[inline]
pub fn get_service_debug_info() -> Result<Vec<ServiceDebugInfo>> {
    default()?.get_service_debug_info()
}

/// Whether `name` is a service name the Android service manager accepts in
/// `addService`: 1 to 127 bytes of `[A-Za-z0-9._/-]`.
///
/// This is AOSP `ServiceManager.cpp` `isValidServiceName` (android17-release),
/// which refuses any other name with `EX_ILLEGAL_ARGUMENT`. `rsb_hub` holds
/// both services and declarations to it, and `rsbinder-topic`'s registry
/// holds topic names to it, so a caller can check a name before it reaches
/// any of them. It answers no question about a name's permission or
/// declaration; the service manager decides those.
pub fn is_valid_service_name(name: &str) -> bool {
    let allowed = |c: u8| c.is_ascii_alphanumeric() || b"._/-".contains(&c);
    (1..=127).contains(&name.len()) && name.bytes().all(allowed)
}

#[cfg(test)]
mod name_tests {
    use super::is_valid_service_name;

    /// The AOSP rule: length in bytes, the four punctuation marks, no other byte (multibyte too).
    #[test]
    fn a_service_name_is_1_to_127_bytes_of_the_aosp_set() {
        let mut names: Vec<(String, bool)> = vec![
            (String::new(), false),
            ("a".into(), true),
            ("android.os.IServiceManager/default".into(), true),
            ("a_b-c.d/E9".into(), true),
            ("é".into(), false),
            ("日本".into(), false),
            ("aé".into(), false),
            ("a".repeat(126), true),
            ("a".repeat(127), true),
            ("a".repeat(128), false),
            // 125 bytes and a two-byte character: 127 bytes, refused for the character.
            (format!("{}é", "a".repeat(125)), false),
        ];
        names.extend((0..=0xffu32).filter_map(char::from_u32).map(|c| {
            let ok = c.is_ascii_alphanumeric() || "._/-".contains(c);
            (format!("a{c}b"), ok)
        }));
        for (name, expected) in &names {
            assert_eq!(is_valid_service_name(name), *expected, "{name:?}");
        }
    }
}

#[cfg(test)]
mod wait_end_tests {
    use super::*;

    /// AOSP `registerForNotifications` refusals: SELinux and a bad name repeat, the rest do not.
    #[test]
    fn only_security_and_illegal_argument_refuse() {
        for refused in [ExceptionCode::Security, ExceptionCode::IllegalArgument] {
            let end = WaitEnd::from_registration(refused.into());
            assert!(matches!(end, WaitEnd::Refused(_)), "{refused:?}: {end:?}");
        }
        // rsb_hub's per-name cap and AOSP's failed callback link are `IllegalState`.
        let end = WaitEnd::from_registration(ExceptionCode::IllegalState.into());
        assert!(matches!(end, WaitEnd::Transient(_)), "{end:?}");
        // A service manager gone between the lookup and the registration.
        let end = WaitEnd::from_registration(StatusCode::DeadObject.into());
        assert!(
            matches!(end, WaitEnd::Transient(StatusCode::DeadObject)),
            "{end:?}"
        );
    }
}

#[cfg(all(test, target_os = "android"))]
mod android_10_tests {
    use super::*;

    /// Android 10: handle 0 resolves on any build; the hub needs the `android_10` feature.
    #[test]
    #[serial_test::serial(binder)]
    fn android_10_hands_out_its_service_manager_only_with_its_feature() {
        if crate::get_android_sdk_version() != sdk_versions::ANDROID_10 {
            return;
        }
        // In a child: `default`'s static keeps a handle-0 proxy the `process_state` tests forbid.
        crate::tests::in_child_process(
            "hub::android_10_tests::android_10_hands_out_its_service_manager_only_with_its_feature",
            || {
                ProcessState::init_default().expect("init_default");
                assert!(ProcessState::as_self().context_object().is_ok());
                let sm = default();
                if cfg!(feature = "android_10") {
                    assert!(sm.is_ok(), "{:?}", sm.err());
                } else {
                    assert_eq!(sm.err(), Some(StatusCode::InvalidOperation));
                }
            },
        );
    }
}
