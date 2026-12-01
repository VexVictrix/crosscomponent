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

/// A Rust type with a component-model type and a canonical-ABI layout.
pub trait ComponentType {
    fn ty() -> ValType;
    /// Canonical-ABI size and alignment (not necessarily Rust's).
    const SIZE: u32;
    const ALIGN: u32;
    /// True when the canonical layout of `[Self]` equals Rust's layout of
    /// `[Self]` and holds no pointers, so a slice can be shared or adopted
    /// as-is instead of being converted element by element.
    const BYTE_COPY: bool = false;
}

macro_rules! scalar_component_type {
    ($($t:ty: $size:literal, $copy:literal;)*) => {$(
        impl ComponentType for $t {
            fn ty() -> ValType { <$t as Scalar>::TY }
            const SIZE: u32 = $size;
            const ALIGN: u32 = $size;
            const BYTE_COPY: bool = $copy;
        }
    )*};
}

scalar_component_type! {
    bool: 1, false; // Rust bool is 1 byte, but any non-zero byte must lift to true
    u8: 1, true; i8: 1, true; u16: 2, true; i16: 2, true;
    u32: 4, true; i32: 4, true; u64: 8, true; i64: 8, true;
    f32: 4, true; f64: 8, true;
    char: 4, false; // canonical char is a u32 that must be validated
}

impl ComponentType for String {
    fn ty() -> ValType {
        ValType::String
    }
    const SIZE: u32 = 8;
    const ALIGN: u32 = 4;
}
impl ComponentType for &str {
    fn ty() -> ValType {
        ValType::String
    }
    const SIZE: u32 = 8;
    const ALIGN: u32 = 4;
}
impl<T: ComponentType> ComponentType for Vec<T> {
    fn ty() -> ValType {
        ValType::List(Box::new(T::ty()))
    }
    const SIZE: u32 = 8;
    const ALIGN: u32 = 4;
}
impl<T: ComponentType> ComponentType for &[T] {
    fn ty() -> ValType {
        ValType::List(Box::new(T::ty()))
    }
    const SIZE: u32 = 8;
    const ALIGN: u32 = 4;
}

pub const fn align_to(n: u32, a: u32) -> u32 {
    n.div_ceil(a) * a
}

pub const fn max(a: u32, b: u32) -> u32 {
    if a > b { a } else { b }
}

/// Layout of a two-case variant (`option`, `result`) with a u8 discriminant.
pub const fn variant2_layout(payload_size: u32, payload_align: u32) -> (u32, u32, u32) {
    let align = max(1, payload_align);
    let payload_off = align_to(1, payload_align);
    (
        align_to(payload_off + payload_size, align),
        align,
        payload_off,
    )
}

impl<T: ComponentType> ComponentType for Option<T> {
    fn ty() -> ValType {
        ValType::Option(Box::new(T::ty()))
    }
    const SIZE: u32 = variant2_layout(T::SIZE, T::ALIGN).0;
    const ALIGN: u32 = variant2_layout(T::SIZE, T::ALIGN).1;
}

/// `()` in a `result` position means "no payload" (`result<_, E>`).
fn payload<T: ComponentType>() -> Option<Box<ValType>> {
    match T::ty() {
        ValType::Tuple(fs) if fs.is_empty() => None,
        t => Some(Box::new(t)),
    }
}

impl<T: ComponentType, E: ComponentType> ComponentType for Result<T, E> {
    fn ty() -> ValType {
        ValType::Result {
            ok: payload::<T>(),
            err: payload::<E>(),
        }
    }
    const SIZE: u32 = variant2_layout(max(T::SIZE, E::SIZE), max(T::ALIGN, E::ALIGN)).0;
    const ALIGN: u32 = variant2_layout(max(T::SIZE, E::SIZE), max(T::ALIGN, E::ALIGN)).1;
}

/// Record layout over `(size, align)` pairs: returns (size, align).
pub const fn record_layout(fields: &[(u32, u32)]) -> (u32, u32) {
    let mut s = 0;
    let mut a = 1;
    let mut i = 0;
    while i < fields.len() {
        s = align_to(s, fields[i].1) + fields[i].0;
        a = max(a, fields[i].1);
        i += 1;
    }
    (align_to(s, a), a)
}

/// A tuple of component values: a parameter list or a result list. Its
/// layout is that of the equivalent record.
pub trait ValTypes: ComponentType {
    fn val_types() -> Vec<ValType>;
}

macro_rules! tuples {
    ($($n:ident)*) => {
        impl<$($n: ComponentType),*> ComponentType for ($($n,)*) {
            fn ty() -> ValType { ValType::Tuple(vec![$($n::ty()),*]) }
            const SIZE: u32 = record_layout(&[$(($n::SIZE, $n::ALIGN)),*]).0;
            const ALIGN: u32 = record_layout(&[$(($n::SIZE, $n::ALIGN)),*]).1;
        }
        impl<$($n: ComponentType),*> ValTypes for ($($n,)*) {
            fn val_types() -> Vec<ValType> { vec![$($n::ty()),*] }
        }
    };
}

tuples!();
tuples!(A);
tuples!(A B);
tuples!(A B C);
tuples!(A B C D);
tuples!(A B C D E);
tuples!(A B C D E F);
tuples!(A B C D E F G);
tuples!(A B C D E F G H);

#[cfg(test)]
mod tests {
    use super::*;

    fn check<T: ComponentType>() {
        let t = T::ty();
        assert_eq!((T::SIZE, T::ALIGN), (t.size(), t.alignment()), "{t:?}");
    }

    #[test]
    fn const_layouts_match_abi() {
        check::<(u8, u32, u16)>();
        check::<Option<u64>>();
        check::<Option<String>>();
        check::<Result<u64, String>>();
        check::<Result<u8, u16>>();
        check::<(Option<String>, Result<u64, String>)>();
        check::<Vec<(u8, f64)>>();
        check::<()>();
        check::<Result<(), String>>();
        check::<Result<(), ()>>();
        assert_eq!(
            <Result<(), ()>>::ty(),
            ValType::Result {
                ok: None,
                err: None
            }
        );
    }
}
