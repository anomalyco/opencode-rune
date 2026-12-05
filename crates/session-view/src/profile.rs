//! Optional CPU/allocator scopes for the desktop frame profiler.
use std::time::Instant;

thread_local! {
    static SCOPES: std::cell::RefCell<std::collections::BTreeMap<&'static str, (f64, u64, u64)>> = const { std::cell::RefCell::new(std::collections::BTreeMap::new()) };
}

pub struct Scope(&'static str, Instant, u64, u64);

pub fn scope(name: &'static str) -> Scope {
    Scope(name, Instant::now(), procwatch::alloc::thread_allocations(), procwatch::alloc::thread_allocated_bytes().unwrap_or(0))
}

impl Drop for Scope {
    fn drop(&mut self) {
        let ms = self.1.elapsed().as_secs_f64() * 1000.0;
        let allocs = procwatch::alloc::thread_allocations() - self.2;
        let bytes = procwatch::alloc::thread_allocated_bytes().unwrap_or(0) - self.3;
        SCOPES.with_borrow_mut(|m| {
            let row = m.entry(self.0).or_default();
            row.0 += ms;
            row.1 += allocs;
            row.2 += bytes;
        });
    }
}

/// Drains inclusive scopes: nested timings and allocations must not be added together.
pub fn take() -> std::collections::BTreeMap<&'static str, (f64, u64, u64)> {
    SCOPES.with_borrow_mut(std::mem::take)
}
