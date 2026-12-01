//! [`Val`] and [`Type`] conversions to and from wasmtime's.

use wasmtime::component as wc;
use wc::types::Type as WType;

use super::ResourceAny;
use crate::shared::error::{Error, Result};
use crate::shared::types::{FuncType, Type};

/// A component value, identical in shape to the browser backend's `Val`
/// (and to `wasmtime::component::Val`).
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

fn boxed(v: Option<Box<Val>>) -> Result<Option<Box<wc::Val>>> {
    v.map(|v| to_wasmtime(*v).map(Box::new)).transpose()
}

pub(crate) fn to_wasmtime(v: Val) -> Result<wc::Val> {
    Ok(match v {
        Val::Bool(x) => wc::Val::Bool(x),
        Val::S8(x) => wc::Val::S8(x),
        Val::U8(x) => wc::Val::U8(x),
        Val::S16(x) => wc::Val::S16(x),
        Val::U16(x) => wc::Val::U16(x),
        Val::S32(x) => wc::Val::S32(x),
        Val::U32(x) => wc::Val::U32(x),
        Val::S64(x) => wc::Val::S64(x),
        Val::U64(x) => wc::Val::U64(x),
        Val::Float32(x) => wc::Val::Float32(x),
        Val::Float64(x) => wc::Val::Float64(x),
        Val::Char(x) => wc::Val::Char(x),
        Val::String(x) => wc::Val::String(x),
        Val::List(xs) => wc::Val::List(xs.into_iter().map(to_wasmtime).collect::<Result<_>>()?),
        Val::Record(fs) => wc::Val::Record(
            fs.into_iter()
                .map(|(n, v)| Ok((n, to_wasmtime(v)?)))
                .collect::<Result<_>>()?,
        ),
        Val::Tuple(xs) => wc::Val::Tuple(xs.into_iter().map(to_wasmtime).collect::<Result<_>>()?),
        Val::Variant(n, v) => wc::Val::Variant(n, boxed(v)?),
        Val::Enum(n) => wc::Val::Enum(n),
        Val::Option(v) => wc::Val::Option(boxed(v)?),
        Val::Result(r) => wc::Val::Result(match r {
            Ok(v) => Ok(boxed(v)?),
            Err(v) => Err(boxed(v)?),
        }),
        Val::Flags(f) => wc::Val::Flags(f),
        Val::Resource(r) => wc::Val::Resource(r),
    })
}

fn unboxed(v: Option<Box<wc::Val>>) -> Result<Option<Box<Val>>> {
    v.map(|v| from_wasmtime(*v).map(Box::new)).transpose()
}

pub(crate) fn from_wasmtime(v: wc::Val) -> Result<Val> {
    Ok(match v {
        wc::Val::Bool(x) => Val::Bool(x),
        wc::Val::S8(x) => Val::S8(x),
        wc::Val::U8(x) => Val::U8(x),
        wc::Val::S16(x) => Val::S16(x),
        wc::Val::U16(x) => Val::U16(x),
        wc::Val::S32(x) => Val::S32(x),
        wc::Val::U32(x) => Val::U32(x),
        wc::Val::S64(x) => Val::S64(x),
        wc::Val::U64(x) => Val::U64(x),
        wc::Val::Float32(x) => Val::Float32(x),
        wc::Val::Float64(x) => Val::Float64(x),
        wc::Val::Char(x) => Val::Char(x),
        wc::Val::String(x) => Val::String(x),
        wc::Val::List(xs) => Val::List(xs.into_iter().map(from_wasmtime).collect::<Result<_>>()?),
        wc::Val::Record(fs) => Val::Record(
            fs.into_iter()
                .map(|(n, v)| Ok((n, from_wasmtime(v)?)))
                .collect::<Result<_>>()?,
        ),
        wc::Val::Tuple(xs) => Val::Tuple(xs.into_iter().map(from_wasmtime).collect::<Result<_>>()?),
        wc::Val::Variant(n, v) => Val::Variant(n, unboxed(v)?),
        wc::Val::Enum(n) => Val::Enum(n),
        wc::Val::Option(v) => Val::Option(unboxed(v)?),
        wc::Val::Result(r) => Val::Result(match r {
            Ok(v) => Ok(unboxed(v)?),
            Err(v) => Err(unboxed(v)?),
        }),
        wc::Val::Flags(f) => Val::Flags(f),
        wc::Val::Resource(r) => Val::Resource(r),
        other => {
            return Err(Error::Unimplemented(match other {
                wc::Val::Map(_) => "map values",
                _ => "future, stream and error-context values (WASI p3)",
            }));
        }
    })
}

pub(crate) fn to_wasmtime_all(vals: &[Val]) -> Result<Vec<wc::Val>> {
    // `Val` isn't `Clone` (resources move), so rebuild through a shallow
    // copy of each value.
    vals.iter().map(|v| to_wasmtime(copy(v))).collect()
}

pub(crate) fn from_wasmtime_all(vals: &[wc::Val]) -> Result<Vec<Val>> {
    vals.iter().cloned().map(from_wasmtime).collect()
}

pub(crate) fn from_wasmtime_into(vals: Vec<wc::Val>, out: &mut [Val]) -> Result<()> {
    for (slot, v) in out.iter_mut().zip(vals) {
        *slot = from_wasmtime(v)?;
    }
    Ok(())
}

/// A copy of `v` (`ResourceAny` is `Copy` natively).
fn copy(v: &Val) -> Val {
    let b = |v: &Option<Box<Val>>| v.as_ref().map(|v| Box::new(copy(v)));
    match v {
        Val::Bool(x) => Val::Bool(*x),
        Val::S8(x) => Val::S8(*x),
        Val::U8(x) => Val::U8(*x),
        Val::S16(x) => Val::S16(*x),
        Val::U16(x) => Val::U16(*x),
        Val::S32(x) => Val::S32(*x),
        Val::U32(x) => Val::U32(*x),
        Val::S64(x) => Val::S64(*x),
        Val::U64(x) => Val::U64(*x),
        Val::Float32(x) => Val::Float32(*x),
        Val::Float64(x) => Val::Float64(*x),
        Val::Char(x) => Val::Char(*x),
        Val::String(x) => Val::String(x.clone()),
        Val::List(xs) => Val::List(xs.iter().map(copy).collect()),
        Val::Record(fs) => Val::Record(fs.iter().map(|(n, v)| (n.clone(), copy(v))).collect()),
        Val::Tuple(xs) => Val::Tuple(xs.iter().map(copy).collect()),
        Val::Variant(n, v) => Val::Variant(n.clone(), b(v)),
        Val::Enum(n) => Val::Enum(n.clone()),
        Val::Option(v) => Val::Option(b(v)),
        Val::Result(r) => Val::Result(match r {
            Ok(v) => Ok(b(v)),
            Err(v) => Err(b(v)),
        }),
        Val::Flags(f) => Val::Flags(f.clone()),
        Val::Resource(r) => Val::Resource(*r),
    }
}

pub(crate) fn ty(t: &WType) -> Type {
    match t {
        WType::Bool => Type::Bool,
        WType::S8 => Type::S8,
        WType::U8 => Type::U8,
        WType::S16 => Type::S16,
        WType::U16 => Type::U16,
        WType::S32 => Type::S32,
        WType::U32 => Type::U32,
        WType::S64 => Type::S64,
        WType::U64 => Type::U64,
        WType::Float32 => Type::Float32,
        WType::Float64 => Type::Float64,
        WType::Char => Type::Char,
        WType::String => Type::String,
        WType::List(l) => Type::List(Box::new(ty(&l.ty()))),
        WType::Record(r) => Type::Record(
            r.fields()
                .map(|f| (f.name.to_string(), ty(&f.ty)))
                .collect(),
        ),
        WType::Tuple(t) => Type::Tuple(t.types().map(|t| ty(&t)).collect()),
        WType::Variant(v) => Type::Variant(
            v.cases()
                .map(|c| (c.name.to_string(), c.ty.as_ref().map(ty)))
                .collect(),
        ),
        WType::Enum(e) => Type::Enum(e.names().map(str::to_string).collect()),
        WType::Option(o) => Type::Option(Box::new(ty(&o.ty()))),
        WType::Result(r) => Type::Result {
            ok: r.ok().map(|t| Box::new(ty(&t))),
            err: r.err().map(|t| Box::new(ty(&t))),
        },
        WType::Flags(f) => Type::Flags(f.names().map(str::to_string).collect()),
        // Resource types are opaque outside their component.
        WType::Own(_) => Type::Own(0),
        WType::Borrow(_) => Type::Borrow(0),
        // Newer proposals: shown as an opaque handle.
        _ => Type::Own(u32::MAX),
    }
}

pub(crate) fn func_type(f: &wc::types::ComponentFunc) -> FuncType {
    FuncType {
        params: f.params().map(|(n, t)| (n.to_string(), ty(&t))).collect(),
        results: f.results().map(|t| ty(&t)).collect(),
    }
}
