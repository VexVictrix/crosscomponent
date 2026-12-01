//! Component types with their names, for reflection and dynamic values.
//!
//! [`ValType`] is what the canonical ABI needs: shapes only. [`Type`] adds
//! the names that WIT gives record fields, variant and enum cases, and
//! flags, which a dynamic caller needs to build or read values.

use super::abi::ValType;

/// A component value type, with names.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Type {
    Bool,
    S8,
    U8,
    S16,
    U16,
    S32,
    U32,
    S64,
    U64,
    Float32,
    Float64,
    Char,
    String,
    List(Box<Type>),
    Record(Vec<(String, Type)>),
    Tuple(Vec<Type>),
    Variant(Vec<(String, Option<Type>)>),
    Enum(Vec<String>),
    Option(Box<Type>),
    Result {
        ok: Option<Box<Type>>,
        err: Option<Box<Type>>,
    },
    Flags(Vec<String>),
    /// An owned handle to the resource of the component's resource table
    /// `n` (opaque outside the component that declares it).
    Own(u32),
    /// A borrowed handle; see [`Type::Own`].
    Borrow(u32),
}

impl Type {
    /// The shape of this type, without names.
    pub fn val_type(&self) -> ValType {
        let b = |t: &Type| Box::new(t.val_type());
        match self {
            Type::Bool => ValType::Bool,
            Type::S8 => ValType::S8,
            Type::U8 => ValType::U8,
            Type::S16 => ValType::S16,
            Type::U16 => ValType::U16,
            Type::S32 => ValType::S32,
            Type::U32 => ValType::U32,
            Type::S64 => ValType::S64,
            Type::U64 => ValType::U64,
            Type::Float32 => ValType::F32,
            Type::Float64 => ValType::F64,
            Type::Char => ValType::Char,
            Type::String => ValType::String,
            Type::List(t) => ValType::List(b(t)),
            Type::Record(fs) => ValType::Record(fs.iter().map(|(_, t)| t.val_type()).collect()),
            Type::Tuple(ts) => ValType::Tuple(ts.iter().map(Type::val_type).collect()),
            Type::Variant(cs) => ValType::Variant(
                cs.iter()
                    .map(|(_, t)| t.as_ref().map(Type::val_type))
                    .collect(),
            ),
            Type::Enum(n) => ValType::Enum(n.len() as u32),
            Type::Option(t) => ValType::Option(b(t)),
            Type::Result { ok, err } => ValType::Result {
                ok: ok.as_deref().map(b),
                err: err.as_deref().map(b),
            },
            Type::Flags(n) => ValType::Flags(n.len() as u32),
            Type::Own(i) => ValType::Own(*i),
            Type::Borrow(i) => ValType::Borrow(*i),
        }
    }
}

/// A component function type, with parameter names.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Default)]
pub struct FuncType {
    pub params: Vec<(String, Type)>,
    pub results: Vec<Type>,
}

impl FuncType {
    pub fn param_types(&self) -> impl Iterator<Item = &Type> {
        self.params.iter().map(|(_, t)| t)
    }
}
