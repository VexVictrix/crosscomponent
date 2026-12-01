//! Reused fiber stacks.
//!
//! Every `call_async` runs on a wasmtime fiber. A store keeps one spare
//! stack, but a nested `call_async` (an import linked from another instance
//! is forwarded that way) needs a second one, and wasmtime's on-demand
//! allocator maps a fresh stack for it and unmaps one again when the outer
//! call returns. That `mmap`/`munmap` pair and the page faults on the new
//! stack were most of the cost of a guest → guest call. This creator keeps
//! freed stacks in a small pool for the engine instead.

use std::ops::Range;
use std::sync::{Arc, Mutex};

use rustix::mm::{MapFlags, MprotectFlags, ProtFlags};

/// Free stacks kept per engine; any more are unmapped.
const MAX_POOLED: usize = 16;

/// One mapping: a guard page at the bottom, then the stack.
struct Region {
    base: *mut u8,
    guard: usize,
    size: usize,
}

// SAFETY: a `Region` owns its mapping; nothing else points into it while it
// is in the pool.
unsafe impl Send for Region {}
unsafe impl Sync for Region {}

impl Region {
    fn map(size: usize) -> wasmtime::Result<Self> {
        let page = rustix::param::page_size();
        let size = size.div_ceil(page) * page;
        let guard = page;
        // SAFETY: a fresh anonymous mapping, not aliased by anything.
        unsafe {
            let base = rustix::mm::mmap_anonymous(
                std::ptr::null_mut(),
                guard + size,
                ProtFlags::READ | ProtFlags::WRITE,
                MapFlags::PRIVATE,
            )?;
            if let Err(e) = rustix::mm::mprotect(base, guard, MprotectFlags::empty()) {
                let _ = rustix::mm::munmap(base, guard + size);
                return Err(e.into());
            }
            Ok(Self {
                base: base.cast(),
                guard,
                size,
            })
        }
    }

    fn zero(&mut self) {
        // SAFETY: the stack part of our own mapping, not in use.
        unsafe { std::ptr::write_bytes(self.base.add(self.guard), 0, self.size) }
    }
}

impl Drop for Region {
    fn drop(&mut self) {
        // SAFETY: our own mapping, no longer in use.
        unsafe {
            let _ = rustix::mm::munmap(self.base.cast(), self.guard + self.size);
        }
    }
}

type Pool = Arc<Mutex<Vec<Region>>>;

/// A [`wasmtime::StackCreator`] that reuses freed stacks.
#[derive(Default)]
pub(crate) struct PooledStacks {
    free: Pool,
}

// SAFETY: stacks are page-aligned, have a guard page below them and are
// zero-filled when first mapped (and when `zeroed` asks for it on reuse).
unsafe impl wasmtime::StackCreator for PooledStacks {
    fn new_stack(
        &self,
        size: usize,
        zeroed: bool,
    ) -> wasmtime::Result<Box<dyn wasmtime::StackMemory>> {
        let page = rustix::param::page_size();
        let want = size.div_ceil(page) * page;
        let reused = {
            let mut free = self.free.lock().unwrap();
            let i = free.iter().rposition(|r| r.size == want);
            i.map(|i| free.swap_remove(i))
        };
        let region = match reused {
            Some(mut r) => {
                if zeroed {
                    r.zero();
                }
                r
            }
            None => Region::map(want)?,
        };
        Ok(Box::new(PooledStack {
            region: Some(region),
            pool: self.free.clone(),
        }))
    }
}

struct PooledStack {
    region: Option<Region>,
    pool: Pool,
}

impl PooledStack {
    fn region(&self) -> &Region {
        self.region.as_ref().unwrap()
    }
}

// SAFETY: the ranges describe our own mapping.
unsafe impl wasmtime::StackMemory for PooledStack {
    fn top(&self) -> *mut u8 {
        let r = self.region();
        // SAFETY: one past the end of the mapping.
        unsafe { r.base.add(r.guard + r.size) }
    }

    fn range(&self) -> Range<usize> {
        let r = self.region();
        let start = r.base as usize + r.guard;
        start..start + r.size
    }

    fn guard_range(&self) -> Range<*mut u8> {
        let r = self.region();
        // SAFETY: inside the mapping.
        r.base..unsafe { r.base.add(r.guard) }
    }
}

impl Drop for PooledStack {
    fn drop(&mut self) {
        let region = self.region.take().unwrap();
        let mut free = self.pool.lock().unwrap();
        if free.len() < MAX_POOLED {
            free.push(region);
        }
    }
}
