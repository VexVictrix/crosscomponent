//! Dynamic component values: [`Val`], for calling functions and defining
//! host functions whose types are only known at runtime.
//!
//! Values move through the same adapters as typed calls: a dynamic call
//! writes its arguments into a canonical-layout buffer in host memory and
//! reads results back from one. The only extra work is walking a [`Codec`],
//! a layout tree computed once per function from its [`Type`]s.

use super::ResourceAny;
use super::host_abi::{Lift, Lower, LowerCx, cc_host_realloc};
use crate::shared::abi::{ValType, discriminant_size, record_offsets, variant_payload_offset};
use crate::shared::error::{Error, Result};
use crate::shared::types::{FuncType, Type};

/// A component value, mirroring `wasmtime::component::Val`.
///
/// Records must list their fields in the type's order, with its names;
/// variants, enums and flags are named by their case or flag names.
#[derive(Debug, PartialEq)]
pub enum Val {
    Bool(bool),
    S8(i8),
    U8(u8),
    S16(i16),
    U16(u16),
    S32(i32),
    U32(u32),
    S64(i64),
    U64(u64),
    Float32(f32),
    Float64(f64),
    Char(char),
    String(String),
    List(Vec<Val>),
    Record(Vec<(String, Val)>),
    Tuple(Vec<Val>),
    Variant(String, Option<Box<Val>>),
    Enum(String),
    Option(Option<Box<Val>>),
    Result(std::result::Result<Option<Box<Val>>, Option<Box<Val>>>),
    Flags(Vec<String>),
    /// An `own` or `borrow` handle.
    Resource(ResourceAny),
}

impl Val {
    fn kind(&self) -> &'static str {
        match self {
            Val::Bool(_) => "bool",
            Val::S8(_) => "s8",
            Val::U8(_) => "u8",
            Val::S16(_) => "s16",
            Val::U16(_) => "u16",
            Val::S32(_) => "s32",
            Val::U32(_) => "u32",
            Val::S64(_) => "s64",
            Val::U64(_) => "u64",
            Val::Float32(_) => "f32",
            Val::Float64(_) => "f64",
            Val::Char(_) => "char",
            Val::String(_) => "string",
            Val::List(_) => "list",
            Val::Record(_) => "record",
            Val::Tuple(_) => "tuple",
            Val::Variant(..) => "variant",
            Val::Enum(_) => "enum",
            Val::Option(_) => "option",
            Val::Result(_) => "result",
            Val::Flags(_) => "flags",
            Val::Resource(_) => "resource",
        }
    }
}

/// How to read and write one type in canonical layout.
#[derive(Debug)]
pub(crate) enum Codec {
    Bool,
    S8,
    U8,
    S16,
    U16,
    S32,
    U32,
    S64,
    U64,
    F32,
    F64,
    Char,
    String,
    List {
        elem: Box<Codec>,
        size: u32,
        align: u32,
    },
    Record(Vec<(String, u32, Codec)>),
    Tuple(Vec<(u32, Codec)>),
    Variant {
        disc: u32,
        payload: u32,
        cases: Vec<(String, Option<Codec>)>,
    },
    Enum {
        disc: u32,
        names: Vec<String>,
    },
    Option {
        payload: u32,
        some: Box<Codec>,
    },
    Result {
        payload: u32,
        ok: Option<Box<Codec>>,
        err: Option<Box<Codec>>,
    },
    Flags {
        size: u32,
        names: Vec<String>,
    },
    Handle,
}

impl Codec {
    pub fn new(ty: &Type) -> Codec {
        let vt = |t: &Type| t.val_type();
        match ty {
            Type::Bool => Codec::Bool,
            Type::S8 => Codec::S8,
            Type::U8 => Codec::U8,
            Type::S16 => Codec::S16,
            Type::U16 => Codec::U16,
            Type::S32 => Codec::S32,
            Type::U32 => Codec::U32,
            Type::S64 => Codec::S64,
            Type::U64 => Codec::U64,
            Type::Float32 => Codec::F32,
            Type::Float64 => Codec::F64,
            Type::Char => Codec::Char,
            Type::String => Codec::String,
            Type::List(e) => {
                let v = vt(e);
                Codec::List {
                    elem: Box::new(Codec::new(e)),
                    size: v.size(),
                    align: v.alignment(),
                }
            }
            Type::Record(fs) => {
                let offs = record_offsets(&fs.iter().map(|(_, t)| vt(t)).collect::<Vec<_>>());
                Codec::Record(
                    fs.iter()
                        .zip(offs)
                        .map(|((n, t), o)| (n.clone(), o, Codec::new(t)))
                        .collect(),
                )
            }
            Type::Tuple(ts) => {
                let offs = record_offsets(&ts.iter().map(vt).collect::<Vec<_>>());
                Codec::Tuple(
                    ts.iter()
                        .zip(offs)
                        .map(|(t, o)| (o, Codec::new(t)))
                        .collect(),
                )
            }
            Type::Variant(cs) => {
                let shapes: Vec<Option<ValType>> =
                    cs.iter().map(|(_, t)| t.as_ref().map(vt)).collect();
                Codec::Variant {
                    disc: discriminant_size(cs.len()),
                    payload: variant_payload_offset(&shapes),
                    cases: cs
                        .iter()
                        .map(|(n, t)| (n.clone(), t.as_ref().map(Codec::new)))
                        .collect(),
                }
            }
            Type::Enum(names) => Codec::Enum {
                disc: discriminant_size(names.len()),
                names: names.clone(),
            },
            Type::Option(t) => Codec::Option {
                payload: variant_payload_offset(&[None, Some(vt(t))]),
                some: Box::new(Codec::new(t)),
            },
            Type::Result { ok, err } => Codec::Result {
                payload: variant_payload_offset(&[ok.as_deref().map(vt), err.as_deref().map(vt)]),
                ok: ok.as_deref().map(|t| Box::new(Codec::new(t))),
                err: err.as_deref().map(|t| Box::new(Codec::new(t))),
            },
            Type::Flags(names) => Codec::Flags {
                size: ValType::Flags(names.len() as u32).size(),
                names: names.clone(),
            },
            Type::Own(_) | Type::Borrow(_) => Codec::Handle,
        }
    }
}

/// The params and results of one function, laid out as tuples.
#[derive(Debug)]
pub(crate) struct FuncCodec {
    pub ty: FuncType,
    pub params: Vec<(u32, Codec)>,
    pub params_layout: (u32, u32),
    pub results: Vec<(u32, Codec)>,
    pub results_layout: (u32, u32),
}

fn tuple_codec(types: &[&Type]) -> (Vec<(u32, Codec)>, (u32, u32)) {
    let shapes: Vec<ValType> = types.iter().map(|t| t.val_type()).collect();
    let offs = record_offsets(&shapes);
    let whole = ValType::Record(shapes);
    (
        types
            .iter()
            .zip(offs)
            .map(|(t, o)| (o, Codec::new(t)))
            .collect(),
        (whole.size(), whole.alignment()),
    )
}

impl FuncCodec {
    pub fn new(ty: &FuncType) -> Self {
        let (params, params_layout) = tuple_codec(&ty.param_types().collect::<Vec<_>>());
        let (results, results_layout) = tuple_codec(&ty.results.iter().collect::<Vec<_>>());
        Self {
            ty: ty.clone(),
            params,
            params_layout,
            results,
            results_layout,
        }
    }

    /// Lower `vals` as the params (or results) tuple at `dst`.
    ///
    /// # Safety
    /// `dst` must have room for the tuple. Pointers written stay valid while
    /// `vals` and `cx` are alive.
    pub unsafe fn store(
        fields: &[(u32, Codec)],
        vals: &[Val],
        dst: *mut u8,
        cx: &mut LowerCx,
    ) -> Result<()> {
        if vals.len() != fields.len() {
            return Err(mismatch(format!(
                "expected {} values, got {}",
                fields.len(),
                vals.len()
            )));
        }
        for ((off, c), v) in fields.iter().zip(vals) {
            unsafe { store(c, v, dst.add(*off as usize), cx)? };
        }
        Ok(())
    }

    /// Lift a tuple at `src` into `out`, taking ownership of its buffers.
    ///
    /// # Safety
    /// `src` must hold a valid canonical tuple of this shape, written by an
    /// adapter.
    pub unsafe fn load(fields: &[(u32, Codec)], src: *const u8, out: &mut [Val]) {
        for ((off, c), slot) in fields.iter().zip(out) {
            *slot = unsafe { load(c, src.add(*off as usize)) };
        }
    }
}

fn mismatch(detail: String) -> Error {
    Error::TypeMismatch {
        name: "value".into(),
        detail,
    }
}

fn wrong(c: &Codec, v: &Val) -> Error {
    mismatch(format!("expected {c:?}, got a {} value", v.kind()))
}

#[inline(always)]
unsafe fn put<X: Copy>(dst: *mut u8, v: X) {
    unsafe { (dst as *mut X).write_unaligned(v) }
}

#[inline(always)]
unsafe fn get<X: Copy>(src: *const u8) -> X {
    unsafe { (src as *const X).read_unaligned() }
}

unsafe fn put_disc(dst: *mut u8, size: u32, d: u32) {
    unsafe {
        match size {
            1 => put(dst, d as u8),
            2 => put(dst, d as u16),
            _ => put(dst, d),
        }
    }
}

unsafe fn get_disc(src: *const u8, size: u32) -> u32 {
    unsafe {
        match size {
            0 => 0,
            1 => get::<u8>(src) as u32,
            2 => get::<u16>(src) as u32,
            _ => get(src),
        }
    }
}

unsafe fn store(c: &Codec, v: &Val, dst: *mut u8, cx: &mut LowerCx) -> Result<()> {
    unsafe {
        match (c, v) {
            (Codec::Bool, Val::Bool(x)) => put(dst, *x as u8),
            (Codec::S8, Val::S8(x)) => put(dst, *x),
            (Codec::U8, Val::U8(x)) => put(dst, *x),
            (Codec::S16, Val::S16(x)) => put(dst, *x),
            (Codec::U16, Val::U16(x)) => put(dst, *x),
            (Codec::S32, Val::S32(x)) => put(dst, *x),
            (Codec::U32, Val::U32(x)) => put(dst, *x),
            (Codec::S64, Val::S64(x)) => put(dst, *x),
            (Codec::U64, Val::U64(x)) => put(dst, *x),
            (Codec::F32, Val::Float32(x)) => put(dst, *x),
            (Codec::F64, Val::Float64(x)) => put(dst, *x),
            (Codec::Char, Val::Char(x)) => put(dst, *x as u32),
            (Codec::String, Val::String(s)) => s.as_str().store(dst, cx),
            (Codec::List { elem, size, align }, Val::List(items)) => {
                let buf = cx.alloc(size * items.len() as u32, *align);
                for (i, item) in items.iter().enumerate() {
                    store(elem, item, buf.add(i * *size as usize), cx)?;
                }
                put(dst, buf as u32);
                put(dst.add(4), items.len() as u32);
            }
            (Codec::Record(fields), Val::Record(vals)) => {
                if fields.len() != vals.len() {
                    return Err(mismatch(format!(
                        "record has {} fields, value has {}",
                        fields.len(),
                        vals.len()
                    )));
                }
                for ((name, off, fc), (vname, fv)) in fields.iter().zip(vals) {
                    if name != vname {
                        return Err(mismatch(format!("expected field `{name}`, got `{vname}`")));
                    }
                    store(fc, fv, dst.add(*off as usize), cx)?;
                }
            }
            (Codec::Tuple(fields), Val::Tuple(vals)) => {
                if fields.len() != vals.len() {
                    return Err(mismatch(format!(
                        "tuple has {} fields, value has {}",
                        fields.len(),
                        vals.len()
                    )));
                }
                for ((off, fc), fv) in fields.iter().zip(vals) {
                    store(fc, fv, dst.add(*off as usize), cx)?;
                }
            }
            (
                Codec::Variant {
                    disc,
                    payload,
                    cases,
                },
                Val::Variant(name, val),
            ) => {
                let i = cases
                    .iter()
                    .position(|(n, _)| n == name)
                    .ok_or_else(|| mismatch(format!("no variant case `{name}`")))?;
                put_disc(dst, *disc, i as u32);
                store_payload(&cases[i].1, val.as_deref(), dst.add(*payload as usize), cx)?;
            }
            (Codec::Enum { disc, names }, Val::Enum(name)) => {
                let i = names
                    .iter()
                    .position(|n| n == name)
                    .ok_or_else(|| mismatch(format!("no enum case `{name}`")))?;
                put_disc(dst, *disc, i as u32);
            }
            (Codec::Option { payload, some }, Val::Option(v)) => match v {
                None => put(dst, 0u8),
                Some(v) => {
                    put(dst, 1u8);
                    store(some, v, dst.add(*payload as usize), cx)?;
                }
            },
            (Codec::Result { payload, ok, err }, Val::Result(r)) => {
                let (d, c, v) = match r {
                    Ok(v) => (0u8, ok, v),
                    Err(v) => (1u8, err, v),
                };
                put(dst, d);
                store_payload(
                    &c.as_deref().map(|c| c as &Codec),
                    v.as_deref(),
                    dst.add(*payload as usize),
                    cx,
                )?;
            }
            (Codec::Flags { size, names }, Val::Flags(set)) => {
                let mut bits = 0u32;
                for f in set {
                    let i = names
                        .iter()
                        .position(|n| n == f)
                        .ok_or_else(|| mismatch(format!("no flag `{f}`")))?;
                    bits |= 1 << i;
                }
                let b = bits.to_le_bytes();
                core::ptr::copy_nonoverlapping(b.as_ptr(), dst, *size as usize);
            }
            (Codec::Handle, Val::Resource(r)) => put(dst, r.handle()),
            (c, v) => return Err(wrong(c, v)),
        }
    }
    Ok(())
}

/// A case payload: present exactly when the case has a type.
unsafe fn store_payload<C: std::borrow::Borrow<Codec>>(
    c: &Option<C>,
    v: Option<&Val>,
    dst: *mut u8,
    cx: &mut LowerCx,
) -> Result<()> {
    match (c, v) {
        (Some(c), Some(v)) => unsafe { store(c.borrow(), v, dst, cx) },
        (None, None) => Ok(()),
        (Some(_), None) => Err(mismatch("missing case payload".into())),
        (None, Some(_)) => Err(mismatch("unexpected case payload".into())),
    }
}

unsafe fn load(c: &Codec, src: *const u8) -> Val {
    unsafe {
        match c {
            Codec::Bool => Val::Bool(get::<u8>(src) != 0),
            Codec::S8 => Val::S8(get(src)),
            Codec::U8 => Val::U8(get(src)),
            Codec::S16 => Val::S16(get(src)),
            Codec::U16 => Val::U16(get(src)),
            Codec::S32 => Val::S32(get(src)),
            Codec::U32 => Val::U32(get(src)),
            Codec::S64 => Val::S64(get(src)),
            Codec::U64 => Val::U64(get(src)),
            Codec::F32 => Val::Float32(get(src)),
            Codec::F64 => Val::Float64(get(src)),
            Codec::Char => Val::Char(char::from_u32(get(src)).unwrap_or('\u{FFFD}')),
            Codec::String => Val::String(String::load(src)),
            Codec::List { elem, size, align } => {
                let (ptr, len): (u32, u32) = (get(src), get(src.add(4)));
                let items = (0..len)
                    .map(|i| load(elem, (ptr + i * size) as *const u8))
                    .collect();
                cc_host_realloc(ptr as i32, (len * size) as i32, *align as i32, 0);
                Val::List(items)
            }
            Codec::Record(fields) => Val::Record(
                fields
                    .iter()
                    .map(|(n, off, fc)| (n.clone(), load(fc, src.add(*off as usize))))
                    .collect(),
            ),
            Codec::Tuple(fields) => Val::Tuple(
                fields
                    .iter()
                    .map(|(off, fc)| load(fc, src.add(*off as usize)))
                    .collect(),
            ),
            Codec::Variant {
                disc,
                payload,
                cases,
            } => {
                let (name, c) = &cases[get_disc(src, *disc) as usize];
                let v = c
                    .as_ref()
                    .map(|c| Box::new(load(c, src.add(*payload as usize))));
                Val::Variant(name.clone(), v)
            }
            Codec::Enum { disc, names } => Val::Enum(names[get_disc(src, *disc) as usize].clone()),
            Codec::Option { payload, some } => Val::Option(
                (get::<u8>(src) != 0).then(|| Box::new(load(some, src.add(*payload as usize)))),
            ),
            Codec::Result { payload, ok, err } => {
                let p = src.add(*payload as usize);
                let at = |c: &Option<Box<Codec>>| c.as_ref().map(|c| Box::new(load(c, p)));
                Val::Result(match get::<u8>(src) {
                    0 => Ok(at(ok)),
                    _ => Err(at(err)),
                })
            }
            Codec::Flags { size, names } => {
                let mut b = [0u8; 4];
                core::ptr::copy_nonoverlapping(src, b.as_mut_ptr(), *size as usize);
                let bits = u32::from_le_bytes(b);
                Val::Flags(
                    names
                        .iter()
                        .enumerate()
                        .filter(|(i, _)| bits & (1 << i) != 0)
                        .map(|(_, n)| n.clone())
                        .collect(),
                )
            }
            Codec::Handle => Val::Resource(ResourceAny::load(src)),
        }
    }
}
