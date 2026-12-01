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

/// Bit position of `name` in `names` (for [`flags!`](crate::flags)).
#[doc(hidden)]
pub const fn flag_index(names: &[&str], name: &str) -> u32 {
    let mut i = 0;
    while i < names.len() {
        let (a, b) = (names[i].as_bytes(), name.as_bytes());
        if a.len() == b.len() {
            let mut j = 0;
            while j < a.len() && a[j] == b[j] {
                j += 1;
            }
            if j == a.len() {
                return i as u32;
            }
        }
        i += 1;
    }
    panic!("unknown flag")
}

/// Canonical size of a `flags` type with `n` labels (at most 32).
#[doc(hidden)]
pub const fn flags_size(n: usize) -> u32 {
    assert!(n <= 32, "a flags type has at most 32 labels");
    match n {
        0 => 0,
        1..=8 => 1,
        9..=16 => 2,
        _ => 4,
    }
}

/// Define a Rust type for a WIT `flags` type, usable in host functions and
/// typed exports on both backends. Declare the flags in the WIT's order,
/// each with its WIT name (the native backend checks names; the browser
/// matches by position).
///
/// ```ignore
/// crosscomponent::flags! {
///     /// flags permissions { read, write, exec }
///     pub struct Permissions {
///         const READ = "read";
///         const WRITE = "write";
///         const EXEC = "exec";
///     }
/// }
/// let rw = Permissions::READ | Permissions::WRITE;
/// assert!(rw.contains(Permissions::READ));
/// ```
#[macro_export]
macro_rules! flags {
    ($(#[$m:meta])* $vis:vis struct $name:ident {
        $($(#[$fm:meta])* const $flag:ident = $wit:literal;)*
    }) => {
        $(#[$m])*
        #[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
        $vis struct $name(u32);

        #[allow(dead_code)]
        impl $name {
            const NAMES: &'static [&'static str] = &[$(stringify!($flag)),*];
            $(
                $(#[$fm])*
                pub const $flag: Self =
                    Self(1 << $crate::shared::typed::flag_index(Self::NAMES, stringify!($flag)));
            )*
            /// No flags set.
            pub const fn empty() -> Self { Self(0) }
            /// Every flag set.
            pub const fn all() -> Self {
                Self(((1u64 << Self::NAMES.len()) - 1) as u32)
            }
            /// The flags as bits, the first flag in bit 0.
            pub const fn bits(self) -> u32 { self.0 }
            /// Flags from bits; bits past the last flag are ignored.
            pub const fn from_bits_truncate(bits: u32) -> Self { Self(bits & Self::all().0) }
            pub const fn is_empty(self) -> bool { self.0 == 0 }
            pub const fn contains(self, other: Self) -> bool { self.0 & other.0 == other.0 }
            pub fn insert(&mut self, other: Self) { self.0 |= other.0 }
            pub fn remove(&mut self, other: Self) { self.0 &= !other.0 }
            pub fn set(&mut self, other: Self, on: bool) {
                if on { self.insert(other) } else { self.remove(other) }
            }
        }

        impl ::core::ops::BitOr for $name {
            type Output = Self;
            fn bitor(self, o: Self) -> Self { Self(self.0 | o.0) }
        }
        impl ::core::ops::BitOrAssign for $name {
            fn bitor_assign(&mut self, o: Self) { self.0 |= o.0 }
        }
        impl ::core::ops::BitAnd for $name {
            type Output = Self;
            fn bitand(self, o: Self) -> Self { Self(self.0 & o.0) }
        }
        impl ::core::ops::BitAndAssign for $name {
            fn bitand_assign(&mut self, o: Self) { self.0 &= o.0 }
        }
        impl ::core::ops::BitXor for $name {
            type Output = Self;
            fn bitxor(self, o: Self) -> Self { Self(self.0 ^ o.0) }
        }
        impl ::core::ops::Sub for $name {
            type Output = Self;
            fn sub(self, o: Self) -> Self { Self(self.0 & !o.0) }
        }
        impl ::core::ops::Not for $name {
            type Output = Self;
            fn not(self) -> Self { Self(!self.0 & Self::all().0) }
        }
        impl ::core::fmt::Debug for $name {
            fn fmt(&self, f: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {
                let set = Self::NAMES
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| self.0 & (1 << i) != 0)
                    .map(|(_, n)| *n);
                write!(f, "{}(", stringify!($name))?;
                for (i, n) in set.enumerate() {
                    if i > 0 { f.write_str(" | ")?; }
                    f.write_str(n)?;
                }
                f.write_str(")")
            }
        }

        impl $crate::shared::typed::ComponentType for $name {
            fn ty() -> $crate::shared::abi::ValType {
                $crate::shared::abi::ValType::Flags(Self::NAMES.len() as u32)
            }
            const SIZE: u32 = $crate::shared::typed::flags_size(Self::NAMES.len());
            const ALIGN: u32 = match Self::SIZE { 0 => 1, s => s };
        }

        #[cfg(target_arch = "wasm32")]
        unsafe impl $crate::web::runtime::host_abi::Lower for $name {
            unsafe fn store(&self, dst: *mut u8, _: &mut $crate::web::runtime::host_abi::LowerCx) {
                let b = self.0.to_le_bytes();
                let n = <Self as $crate::shared::typed::ComponentType>::SIZE as usize;
                unsafe { ::core::ptr::copy_nonoverlapping(b.as_ptr(), dst, n) }
            }
        }

        #[cfg(target_arch = "wasm32")]
        unsafe impl $crate::web::runtime::host_abi::Lift for $name {
            unsafe fn load(src: *const u8) -> Self {
                let mut b = [0u8; 4];
                let n = <Self as $crate::shared::typed::ComponentType>::SIZE as usize;
                unsafe { ::core::ptr::copy_nonoverlapping(src, b.as_mut_ptr(), n) };
                Self::from_bits_truncate(u32::from_le_bytes(b))
            }
        }

        // Natively: wasmtime's traits, delegated to a flags type that
        // wasmtime's own macro generates (it typechecks the names).
        #[cfg(not(target_arch = "wasm32"))]
        const _: () = {
            use $crate::__private::wasmtime;
            use wasmtime::component::__internal as wi;
            wasmtime::component::flags! {
                Hidden { $(#[component(name = $wit)] const $flag;)* }
            }
            impl $name {
                fn __to_hidden(self) -> Hidden {
                    let mut h = Hidden::empty();
                    $(if self.contains(Self::$flag) { h |= Hidden::$flag; })*
                    h
                }
                fn __from_hidden(h: Hidden) -> Self {
                    let mut s = Self::empty();
                    $(if h.contains(Hidden::$flag) { s.insert(Self::$flag); })*
                    s
                }
            }
            unsafe impl wasmtime::component::ComponentType for $name {
                type Lower = <Hidden as wasmtime::component::ComponentType>::Lower;
                const ABI: wi::CanonicalAbiInfo =
                    <Hidden as wasmtime::component::ComponentType>::ABI;
                fn typecheck(
                    ty: &wi::InterfaceType,
                    types: &wi::InstanceType<'_>,
                ) -> wasmtime::Result<()> {
                    <Hidden as wasmtime::component::ComponentType>::typecheck(ty, types)
                }
            }
            unsafe impl wasmtime::component::Lower for $name {
                fn linear_lower_to_flat<U>(
                    &self,
                    cx: &mut wi::LowerContext<'_, U>,
                    ty: wi::InterfaceType,
                    dst: &mut ::core::mem::MaybeUninit<Self::Lower>,
                ) -> wasmtime::Result<()> {
                    <Hidden as wasmtime::component::Lower>::linear_lower_to_flat(
                        &self.__to_hidden(), cx, ty, dst,
                    )
                }
                fn linear_lower_to_memory<U>(
                    &self,
                    cx: &mut wi::LowerContext<'_, U>,
                    ty: wi::InterfaceType,
                    offset: usize,
                ) -> wasmtime::Result<()> {
                    <Hidden as wasmtime::component::Lower>::linear_lower_to_memory(
                        &self.__to_hidden(), cx, ty, offset,
                    )
                }
            }
            unsafe impl wasmtime::component::Lift for $name {
                fn linear_lift_from_flat(
                    cx: &mut wi::LiftContext<'_>,
                    ty: wi::InterfaceType,
                    src: &Self::Lower,
                ) -> wasmtime::Result<Self> {
                    <Hidden as wasmtime::component::Lift>::linear_lift_from_flat(cx, ty, src)
                        .map(Self::__from_hidden)
                }
                fn linear_lift_from_memory(
                    cx: &mut wi::LiftContext<'_>,
                    ty: wi::InterfaceType,
                    bytes: &[u8],
                ) -> wasmtime::Result<Self> {
                    <Hidden as wasmtime::component::Lift>::linear_lift_from_memory(cx, ty, bytes)
                        .map(Self::__from_hidden)
                }
            }
        };
    };
}

#[cfg(test)]
mod flags_tests {
    crate::flags! {
        struct Small { const A = "a"; const B = "b"; const C = "c"; }
    }
    crate::flags! {
        struct Wide {
            const F0 = "f0"; const F1 = "f1"; const F2 = "f2"; const F3 = "f3"; const F4 = "f4";
            const F5 = "f5"; const F6 = "f6"; const F7 = "f7"; const F8 = "f8"; const F9 = "f9";
        }
    }

    #[test]
    fn flags_layout_and_ops() {
        use super::ComponentType;
        use crate::shared::abi::ValType;
        assert_eq!((Small::SIZE, Small::ALIGN), (1, 1));
        assert_eq!((Wide::SIZE, Wide::ALIGN), (2, 2));
        assert_eq!(Small::ty(), ValType::Flags(3));
        assert_eq!(Small::C.bits(), 4);
        assert_eq!(Wide::F9.bits(), 512);
        let ab = Small::A | Small::B;
        assert!(ab.contains(Small::A) && !ab.contains(Small::C));
        assert_eq!(!ab, Small::C);
        assert_eq!(Small::all().bits(), 7);
        assert_eq!(Small::from_bits_truncate(0xff), Small::all());
        assert_eq!(format!("{ab:?}"), "Small(A | B)");
    }
}
