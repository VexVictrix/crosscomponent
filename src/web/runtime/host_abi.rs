//! Rust host values ↔ canonical-ABI bytes in the host's own linear memory.
//!
//! On wasm32 a Rust pointer *is* an address in the host's memory, and host →
//! guest adapters read that memory directly (memory 0). So lowering a
//! `&str` just writes `(ptr, len)` pointing at the Rust string's own bytes:
//! there is no host-side copy. The adapter's `memory.copy` into the guest is
//! the only copy.
//!
//! Lifting adopts buffers the adapter allocated with [`cc_host_realloc`]:
//! `String` and byte-copyable `Vec<T>` take ownership with no copy at all.

use std::alloc::{Layout, alloc, dealloc, handle_alloc_error, realloc};

use crate::shared::typed::{ComponentType, align_to, max, variant2_layout};

/// The host's `realloc`, passed to adapters as the caller's allocator. Same
/// contract as a component's `cabi_realloc`.
pub extern "C" fn cc_host_realloc(old: i32, old_size: i32, align: i32, new_size: i32) -> i32 {
    let (old, old_size, align, new_size) = (
        old as usize,
        old_size as usize,
        align as usize,
        new_size as usize,
    );
    unsafe {
        if new_size == 0 {
            if old_size != 0 {
                dealloc(
                    old as *mut u8,
                    Layout::from_size_align_unchecked(old_size, align),
                );
            }
            return align as i32; // dangling but aligned, like Vec's
        }
        let layout = Layout::from_size_align(new_size, align).expect("bad realloc layout");
        let p = if old_size == 0 {
            alloc(layout)
        } else {
            realloc(
                old as *mut u8,
                Layout::from_size_align_unchecked(old_size, align),
                new_size,
            )
        };
        if p.is_null() {
            handle_alloc_error(layout);
        }
        p as i32
    }
}

/// Free a buffer that came from [`cc_host_realloc`].
unsafe fn free(ptr: u32, size: u32, align: u32) {
    if size != 0 {
        unsafe {
            dealloc(
                ptr as *mut u8,
                Layout::from_size_align_unchecked(size as usize, align as usize),
            )
        }
    }
}

/// Temporary buffers that must stay alive for the duration of one call.
#[derive(Default)]
pub struct LowerCx {
    temps: Vec<(u32, u32, u32)>,
}

impl LowerCx {
    pub(crate) fn alloc(&mut self, size: u32, align: u32) -> *mut u8 {
        let p = cc_host_realloc(0, 0, align as i32, size as i32) as u32;
        self.temps.push((p, size, align));
        p as *mut u8
    }
}

impl Drop for LowerCx {
    fn drop(&mut self) {
        for &(p, s, a) in &self.temps {
            unsafe { free(p, s, a) }
        }
    }
}

#[inline(always)]
unsafe fn put<T: Copy>(dst: *mut u8, off: u32, v: T) {
    unsafe { (dst.add(off as usize) as *mut T).write_unaligned(v) }
}

#[inline(always)]
unsafe fn get<T: Copy>(src: *const u8, off: u32) -> T {
    unsafe { (src.add(off as usize) as *const T).read_unaligned() }
}

/// Write `self` in canonical layout at `dst` (host memory).
///
/// # Safety
/// `dst` must have room for `Self::SIZE` bytes. Any pointers written are only
/// valid while `self` and `cx` are alive.
pub unsafe trait Lower: ComponentType {
    unsafe fn store(&self, dst: *mut u8, cx: &mut LowerCx);
}

/// Read a `Self` in canonical layout from `src`, taking ownership of any
/// buffers it points to (they were allocated by [`cc_host_realloc`]).
///
/// # Safety
/// `src` must hold a valid canonical value of this type, produced by an adapter.
pub unsafe trait Lift: ComponentType + Sized {
    unsafe fn load(src: *const u8) -> Self;
}

macro_rules! prim {
    ($($t:ty),*) => {$(
        unsafe impl Lower for $t {
            #[inline(always)]
            unsafe fn store(&self, dst: *mut u8, _: &mut LowerCx) { unsafe { put(dst, 0, *self) } }
        }
        unsafe impl Lift for $t {
            #[inline(always)]
            unsafe fn load(src: *const u8) -> Self { unsafe { get(src, 0) } }
        }
    )*};
}
prim!(u8, i8, u16, i16, u32, i32, u64, i64, f32, f64);

unsafe impl Lower for bool {
    unsafe fn store(&self, dst: *mut u8, _: &mut LowerCx) {
        unsafe { put(dst, 0, *self as u8) }
    }
}
unsafe impl Lift for bool {
    unsafe fn load(src: *const u8) -> Self {
        unsafe { get::<u8>(src, 0) != 0 }
    }
}
unsafe impl Lower for char {
    unsafe fn store(&self, dst: *mut u8, _: &mut LowerCx) {
        unsafe { put(dst, 0, *self as u32) }
    }
}
unsafe impl Lift for char {
    unsafe fn load(src: *const u8) -> Self {
        char::from_u32(unsafe { get(src, 0) }).unwrap_or('\u{FFFD}')
    }
}

unsafe impl Lower for &str {
    unsafe fn store(&self, dst: *mut u8, _: &mut LowerCx) {
        unsafe {
            put(dst, 0, self.as_ptr() as u32);
            put(dst, 4, self.len() as u32);
        }
    }
}
unsafe impl Lower for String {
    unsafe fn store(&self, dst: *mut u8, cx: &mut LowerCx) {
        unsafe { self.as_str().store(dst, cx) }
    }
}
unsafe impl Lift for String {
    unsafe fn load(src: *const u8) -> Self {
        let (ptr, len): (u32, u32) = unsafe { (get(src, 0), get(src, 4)) };
        // Allocated with (size = len, align = 1): exactly Vec<u8>'s layout
        // at capacity len, so we can adopt it.
        let bytes = unsafe { Vec::from_raw_parts(ptr as *mut u8, len as usize, len as usize) };
        String::from_utf8(bytes)
            .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
    }
}

unsafe impl<T: Lower> Lower for &[T] {
    unsafe fn store(&self, dst: *mut u8, cx: &mut LowerCx) {
        let ptr = if T::BYTE_COPY {
            // Canonical layout == Rust layout: point at the slice itself.
            self.as_ptr() as u32
        } else {
            let buf = cx.alloc(T::SIZE * self.len() as u32, T::ALIGN);
            for (i, v) in self.iter().enumerate() {
                unsafe { v.store(buf.add(i * T::SIZE as usize), cx) }
            }
            buf as u32
        };
        unsafe {
            put(dst, 0, ptr);
            put(dst, 4, self.len() as u32);
        }
    }
}
unsafe impl<T: Lower> Lower for Vec<T> {
    unsafe fn store(&self, dst: *mut u8, cx: &mut LowerCx) {
        unsafe { self.as_slice().store(dst, cx) }
    }
}
unsafe impl<T: Lift> Lift for Vec<T> {
    unsafe fn load(src: *const u8) -> Self {
        let (ptr, len): (u32, u32) = unsafe { (get(src, 0), get(src, 4)) };
        if T::BYTE_COPY {
            // Allocated as (len * size_of::<T>(), align_of::<T>()): adopt it.
            unsafe { Vec::from_raw_parts(ptr as *mut T, len as usize, len as usize) }
        } else {
            let v = (0..len)
                .map(|i| unsafe { T::load((ptr + i * T::SIZE) as *const u8) })
                .collect();
            unsafe { free(ptr, len * T::SIZE, T::ALIGN) };
            v
        }
    }
}

unsafe impl<T: Lower> Lower for Option<T> {
    unsafe fn store(&self, dst: *mut u8, cx: &mut LowerCx) {
        let off = variant2_layout(T::SIZE, T::ALIGN).2;
        unsafe {
            match self {
                None => put(dst, 0, 0u8),
                Some(v) => {
                    put(dst, 0, 1u8);
                    v.store(dst.add(off as usize), cx);
                }
            }
        }
    }
}
unsafe impl<T: Lift> Lift for Option<T> {
    unsafe fn load(src: *const u8) -> Self {
        let off = variant2_layout(T::SIZE, T::ALIGN).2;
        unsafe { (get::<u8>(src, 0) != 0).then(|| T::load(src.add(off as usize))) }
    }
}

unsafe impl<T: Lower, E: Lower> Lower for Result<T, E> {
    unsafe fn store(&self, dst: *mut u8, cx: &mut LowerCx) {
        let off = variant2_layout(max(T::SIZE, E::SIZE), max(T::ALIGN, E::ALIGN)).2 as usize;
        unsafe {
            match self {
                Ok(v) => {
                    put(dst, 0, 0u8);
                    v.store(dst.add(off), cx);
                }
                Err(e) => {
                    put(dst, 0, 1u8);
                    e.store(dst.add(off), cx);
                }
            }
        }
    }
}
unsafe impl<T: Lift, E: Lift> Lift for Result<T, E> {
    unsafe fn load(src: *const u8) -> Self {
        let off = variant2_layout(max(T::SIZE, E::SIZE), max(T::ALIGN, E::ALIGN)).2 as usize;
        unsafe {
            match get::<u8>(src, 0) {
                0 => Ok(T::load(src.add(off))),
                _ => Err(E::load(src.add(off))),
            }
        }
    }
}

macro_rules! tuple_abi {
    ($($n:ident $i:tt)*) => {
        unsafe impl<$($n: Lower),*> Lower for ($($n,)*) {
            #[allow(unused_variables, unused_mut, unused_assignments)]
            #[inline(always)]
            unsafe fn store(&self, dst: *mut u8, cx: &mut LowerCx) {
                let mut off = 0u32;
                $(
                    off = align_to(off, $n::ALIGN);
                    unsafe { self.$i.store(dst.add(off as usize), cx) };
                    off += $n::SIZE;
                )*
            }
        }
        unsafe impl<$($n: Lift),*> Lift for ($($n,)*) {
            #[allow(unused_variables, unused_mut, unused_assignments, clippy::unused_unit)]
            #[inline(always)]
            unsafe fn load(src: *const u8) -> Self {
                let mut off = 0u32;
                ($({
                    off = align_to(off, $n::ALIGN);
                    let v = unsafe { $n::load(src.add(off as usize)) };
                    off += $n::SIZE;
                    v
                },)*)
            }
        }
    };
}

tuple_abi!();
tuple_abi!(A 0);
tuple_abi!(A 0 B 1);
tuple_abi!(A 0 B 1 C 2);
tuple_abi!(A 0 B 1 C 2 D 3);
tuple_abi!(A 0 B 1 C 2 D 3 E 4);
tuple_abi!(A 0 B 1 C 2 D 3 E 4 F 5);
tuple_abi!(A 0 B 1 C 2 D 3 E 4 F 5 G 6);
tuple_abi!(A 0 B 1 C 2 D 3 E 4 F 5 G 6 H 7);

/// An 8-aligned scratch buffer, on the stack when small. Never zeroed: the
/// lowering or the adapter writes every byte that is later read.
pub enum Scratch {
    Stack(core::mem::MaybeUninit<[u64; 32]>),
    Heap(Vec<u64>),
}

impl Scratch {
    #[inline(always)]
    pub fn new(size: u32) -> Self {
        if size <= 256 {
            Scratch::Stack(core::mem::MaybeUninit::uninit())
        } else {
            Scratch::Heap(vec![0; (size as usize).div_ceil(8)])
        }
    }
    #[inline(always)]
    pub fn ptr(&mut self) -> *mut u8 {
        match self {
            Scratch::Stack(a) => a.as_mut_ptr() as *mut u8,
            Scratch::Heap(v) => v.as_mut_ptr() as *mut u8,
        }
    }
}
