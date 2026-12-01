//! Rust types ↔ component value types, for typed function handles.
//!
//! Phase 1 covers scalars, which pass as plain core values with no memory
//! involved. Phase 2 extends this to strings, lists, records, etc. through
//! `Lower` / `Lift` traits over the canonical-ABI layout.

use super::abi::ValType;

/// A component scalar with a fixed core representation.
pub trait Scalar: Copy + 'static {
    /// The core wasm value type it flattens to (`i32`, `i64`, `f32`, `f64`).
    type Core: Copy + 'static;
    const TY: ValType;
    fn lower(self) -> Self::Core;
    fn lift(core: Self::Core) -> Self;
}

macro_rules! scalar {
    ($($t:ty => $core:ty, $vt:ident, |$x:ident| $lower:expr, |$c:ident| $lift:expr;)*) => {$(
        impl Scalar for $t {
            type Core = $core;
            const TY: ValType = ValType::$vt;
            #[inline(always)]
            fn lower(self) -> $core { let $x = self; $lower }
            #[inline(always)]
            fn lift($c: $core) -> Self { $lift }
        }
    )*};
}

scalar! {
    bool => i32, Bool, |x| x as i32, |c| c != 0;
    u8 => i32, U8, |x| x as i32, |c| c as u8;
    i8 => i32, S8, |x| x as i32, |c| c as i8;
    u16 => i32, U16, |x| x as i32, |c| c as u16;
    i16 => i32, S16, |x| x as i32, |c| c as i16;
    u32 => i32, U32, |x| x as i32, |c| c as u32;
    i32 => i32, S32, |x| x, |c| c;
    u64 => i64, U64, |x| x as i64, |c| c as u64;
    i64 => i64, S64, |x| x, |c| c;
    f32 => f32, F32, |x| x, |c| c;
    f64 => f64, F64, |x| x, |c| c;
    // The canonical ABI traps on an invalid scalar value; we map it to U+FFFD.
    char => i32, Char, |x| x as i32, |c| char::from_u32(c as u32).unwrap_or('\u{FFFD}');
}

/// A tuple of component values: a parameter list or a result list.
pub trait ValTypes {
    fn val_types() -> Vec<ValType>;
}

macro_rules! val_types {
    ($($n:ident)*) => {
        impl<$($n: Scalar),*> ValTypes for ($($n,)*) {
            fn val_types() -> Vec<ValType> { vec![$($n::TY),*] }
        }
    };
}

val_types!();
val_types!(A);
val_types!(A B);
val_types!(A B C);
val_types!(A B C D);
val_types!(A B C D E);
val_types!(A B C D E F);
