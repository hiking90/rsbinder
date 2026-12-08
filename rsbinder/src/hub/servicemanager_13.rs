// Copyright 2022 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

include!(concat!(env!("OUT_DIR"), "/service_manager_13.rs"));

crate::hub::impl_sm_module_body! {
    crate::hub::sm_declared_helpers!();
    crate::hub::sm_connection_info!();
}
