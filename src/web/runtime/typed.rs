//! Calling a host-table slot as a typed Rust function pointer.

use crate::shared::typed::Scalar;

/// Parameter tuples that can call a table slot directly, with results `R`.
///
/// # Safety
/// The implementation transmutes a table index into an `extern "C" fn` whose
/// core signature is derived from the Rust types. Callers must ensure the
/// funcref in that slot has exactly that core type, or `call_indirect` traps.
pub unsafe trait DirectCall<R> {
    /// # Safety
    /// See the trait docs.
    unsafe fn call(self, table_index: u32) -> R;
}

macro_rules! direct_call {
    ($($p:ident $i:tt)*) => {
        unsafe impl<$($p: Scalar),*> DirectCall<()> for ($($p,)*) {
            #[inline(always)]
            unsafe fn call(self, idx: u32) {
                let f: extern "C" fn($($p::Core),*) =
                    unsafe { core::mem::transmute::<usize, extern "C" fn($($p::Core),*)>(idx as usize) };
                f($(self.$i.lower()),*)
            }
        }
        unsafe impl<$($p: Scalar,)* R: Scalar> DirectCall<(R,)> for ($($p,)*) {
            #[inline(always)]
            unsafe fn call(self, idx: u32) -> (R,) {
                let f: extern "C" fn($($p::Core),*) -> R::Core =
                    unsafe { core::mem::transmute::<usize, extern "C" fn($($p::Core),*) -> R::Core>(idx as usize) };
                (R::lift(f($(self.$i.lower()),*)),)
            }
        }
    };
}

direct_call!();
direct_call!(A 0);
direct_call!(A 0 B 1);
direct_call!(A 0 B 1 C 2);
direct_call!(A 0 B 1 C 2 D 3);
direct_call!(A 0 B 1 C 2 D 3 E 4);
direct_call!(A 0 B 1 C 2 D 3 E 4 F 5);
