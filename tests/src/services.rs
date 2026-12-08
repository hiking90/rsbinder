// Copyright 2026 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! What `test_service`, `test_service_async` and the client tests agree on.

use std::sync::Arc;

use rsbinder::hub;
use rsbinder::shared_memory::{self, MemoryBase, MemoryHeapBase};

/// Plan 4-7a E4: the `android.utils.IMemory` window's service name.
pub const SHM_SERVICE_NAME: &str = "rsbinder.test.shm";
/// What the server writes at the window's offset 0 before registering.
pub const SHM_PATTERN: &[u8] = b"kernel-shm-from-server";

/// A second `ITestService` node that only the cache-pin race reproducer looks up.
pub const CACHE_PIN_SERVICE_NAME: &str = "rsbinder.test.cache_pin";

/// Registers an `IMemory` window over a memfd heap under [`SHM_SERVICE_NAME`].
///
/// The client maps it through fd passing and reads [`SHM_PATTERN`], written here from the
/// server's own mapping. A target with no heap to serve it from (FreeBSD on a broker) goes
/// without the service.
pub fn register_shm_service() {
    if !shared_memory::is_supported() {
        return;
    }
    let page = rustix::param::page_size();
    let shm_heap = Arc::new(MemoryHeapBase::new(page * 2, 0).expect("shared memory heap"));
    shm_heap
        .write_at(page, SHM_PATTERN)
        .expect("write shared memory pattern");
    let shm_memory = Arc::new(
        MemoryBase::new(
            shm_heap.clone(),
            shared_memory::export_heap(shm_heap.clone()),
            page,
            page,
        )
        .expect("shared memory window"),
    );
    hub::add_service(SHM_SERVICE_NAME, shm_memory.export())
        .expect("Could not register shm service");
}
