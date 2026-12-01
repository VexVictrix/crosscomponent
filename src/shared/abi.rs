//! Canonical ABI: component value types, their memory layout, and how they
//! flatten to core wasm values. Follows the component-model spec's
//! `CanonicalABI.md` (`alignment`, `elem_size`, `flatten_type`,
//! `flatten_functype`).
//!
//! Every backend uses this, so a type laid out here has the same layout on the
//! web and native backends.

/// A core wasm value type, as seen after flattening.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CoreType {
    I32,
    I64,
    F32,
    F64,
}

pub const MAX_FLAT_PARAMS: usize = 16;
pub const MAX_FLAT_RESULTS: usize = 1;

/// A component-model value type. Resources are identified by an index into
/// the owning component's resource table.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ValType {
    Bool,
    U8,
    S8,
    U16,
    S16,
    U32,
    S32,
    U64,
    S64,
    F32,
    F64,
    Char,
    String,
    List(Box<ValType>),
    Record(Vec<ValType>),
    Tuple(Vec<ValType>),
    /// One entry per case; `None` means the case has no payload.
    Variant(Vec<Option<ValType>>),
    /// Number of cases.
    Enum(u32),
    Option(Box<ValType>),
    Result {
        ok: Option<Box<ValType>>,
        err: Option<Box<ValType>>,
    },
    /// Number of labels (at most 32, per the current spec).
    Flags(u32),
    Own(u32),
    Borrow(u32),
}

fn align_to(n: u32, align: u32) -> u32 {
    n.div_ceil(align) * align
}

fn discriminant_type(cases: usize) -> ValType {
    match cases {
        0..=0xff => ValType::U8,
        0x100..=0xffff => ValType::U16,
        _ => ValType::U32,
    }
}

impl ValType {
    /// Lowers sugar types (`tuple`, `enum`, `option`, `result`) to the
    /// record/variant they are defined as. Returns `None` for types that are
    /// already primitive.
    pub fn desugar(&self) -> Option<ValType> {
        Some(match self {
            ValType::Tuple(ts) => ValType::Record(ts.clone()),
            ValType::Enum(n) => ValType::Variant(vec![None; *n as usize]),
            ValType::Option(t) => ValType::Variant(vec![None, Some((**t).clone())]),
            ValType::Result { ok, err } => {
                ValType::Variant(vec![ok.as_deref().cloned(), err.as_deref().cloned()])
            }
            _ => return None,
        })
    }

    pub fn alignment(&self) -> u32 {
        if let Some(d) = self.desugar() {
            return d.alignment();
        }
        match self {
            ValType::Bool | ValType::U8 | ValType::S8 => 1,
            ValType::U16 | ValType::S16 => 2,
            ValType::U32 | ValType::S32 | ValType::F32 | ValType::Char => 4,
            ValType::U64 | ValType::S64 | ValType::F64 => 8,
            ValType::String | ValType::List(_) => 4,
            ValType::Own(_) | ValType::Borrow(_) => 4,
            ValType::Record(fs) => fs.iter().map(|f| f.alignment()).max().unwrap_or(1),
            ValType::Variant(cs) => discriminant_type(cs.len())
                .alignment()
                .max(max_case_alignment(cs)),
            ValType::Flags(n) => match n {
                0..=8 => 1,
                9..=16 => 2,
                _ => 4,
            },
            _ => unreachable!("desugared above"),
        }
    }

    pub fn size(&self) -> u32 {
        if let Some(d) = self.desugar() {
            return d.size();
        }
        match self {
            ValType::Bool | ValType::U8 | ValType::S8 => 1,
            ValType::U16 | ValType::S16 => 2,
            ValType::U32 | ValType::S32 | ValType::F32 | ValType::Char => 4,
            ValType::U64 | ValType::S64 | ValType::F64 => 8,
            ValType::String | ValType::List(_) => 8,
            ValType::Own(_) | ValType::Borrow(_) => 4,
            ValType::Record(fs) => {
                let mut s = 0;
                for f in fs {
                    s = align_to(s, f.alignment()) + f.size();
                }
                align_to(s, self.alignment())
            }
            ValType::Variant(cs) => {
                let mut s = discriminant_type(cs.len()).size();
                s = align_to(s, max_case_alignment(cs));
                s += cs.iter().flatten().map(|c| c.size()).max().unwrap_or(0);
                align_to(s, self.alignment())
            }
            ValType::Flags(n) => match n {
                0 => 0,
                1..=8 => 1,
                9..=16 => 2,
                _ => 4,
            },
            _ => unreachable!("desugared above"),
        }
    }

    /// Appends this type's flattened core types to `out`.
    pub fn flatten_into(&self, out: &mut Vec<CoreType>) {
        if let Some(d) = self.desugar() {
            return d.flatten_into(out);
        }
        match self {
            ValType::Bool
            | ValType::U8
            | ValType::S8
            | ValType::U16
            | ValType::S16
            | ValType::U32
            | ValType::S32
            | ValType::Char
            | ValType::Own(_)
            | ValType::Borrow(_) => out.push(CoreType::I32),
            ValType::U64 | ValType::S64 => out.push(CoreType::I64),
            ValType::F32 => out.push(CoreType::F32),
            ValType::F64 => out.push(CoreType::F64),
            ValType::String | ValType::List(_) => {
                out.extend([CoreType::I32, CoreType::I32]);
            }
            ValType::Flags(n) => {
                if *n > 0 {
                    out.push(CoreType::I32);
                }
            }
            ValType::Record(fs) => fs.iter().for_each(|f| f.flatten_into(out)),
            ValType::Variant(cs) => {
                let mut payload: Vec<CoreType> = Vec::new();
                for case in cs.iter().flatten() {
                    for (i, ft) in case.flatten().into_iter().enumerate() {
                        match payload.get_mut(i) {
                            Some(slot) => *slot = join(*slot, ft),
                            None => payload.push(ft),
                        }
                    }
                }
                discriminant_type(cs.len()).flatten_into(out);
                out.extend(payload);
            }
            _ => unreachable!("desugared above"),
        }
    }

    pub fn flatten(&self) -> Vec<CoreType> {
        let mut v = Vec::new();
        self.flatten_into(&mut v);
        v
    }

    /// True if values of this type contain no pointers or handles, so a
    /// contiguous array of them can be moved with one `memory.copy`. This is
    /// the bulk-copy fast path for `list<T>`.
    pub fn is_plain_bytes(&self) -> bool {
        if let Some(d) = self.desugar() {
            return d.is_plain_bytes();
        }
        match self {
            ValType::String | ValType::List(_) | ValType::Own(_) | ValType::Borrow(_) => false,
            // Bool and char have invalid bit patterns, but a Rust→Rust copy
            // preserves validity, so they still count as plain bytes here.
            ValType::Record(fs) => fs.iter().all(ValType::is_plain_bytes),
            ValType::Variant(cs) => cs.iter().flatten().all(ValType::is_plain_bytes),
            _ => true,
        }
    }

    /// True if this type, wherever it appears, needs linear memory, a realloc
    /// call, or a handle table to pass between components.
    pub fn needs_memory(&self) -> bool {
        if let Some(d) = self.desugar() {
            return d.needs_memory();
        }
        match self {
            ValType::String | ValType::List(_) | ValType::Own(_) | ValType::Borrow(_) => true,
            ValType::Record(fs) => fs.iter().any(ValType::needs_memory),
            ValType::Variant(cs) => cs.iter().flatten().any(ValType::needs_memory),
            _ => false,
        }
    }
}

/// Byte offset of each field in a record.
pub fn record_offsets(fields: &[ValType]) -> Vec<u32> {
    let mut s = 0;
    fields
        .iter()
        .map(|f| {
            s = align_to(s, f.alignment());
            let off = s;
            s += f.size();
            off
        })
        .collect()
}

/// Size in bytes of a variant's discriminant.
pub fn discriminant_size(cases: usize) -> u32 {
    discriminant_type(cases).size()
}

/// Byte offset of a variant's payload.
pub fn variant_payload_offset(cases: &[Option<ValType>]) -> u32 {
    align_to(discriminant_size(cases.len()), max_case_alignment(cases))
}

fn max_case_alignment(cases: &[Option<ValType>]) -> u32 {
    cases
        .iter()
        .flatten()
        .map(|c| c.alignment())
        .max()
        .unwrap_or(1)
}

fn join(a: CoreType, b: CoreType) -> CoreType {
    use CoreType::*;
    match (a, b) {
        _ if a == b => a,
        (I32, F32) | (F32, I32) => I32,
        _ => I64,
    }
}

/// How a component encodes `string` values in its linear memory. UTF-8 is
/// the default (and what the Rust host uses). UTF-16 strings are transcoded
/// by the adapter, inside wasm.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum StringEncoding {
    #[default]
    Utf8,
    /// `len` counts 16-bit code units; data is 2-aligned.
    Utf16,
    /// `latin1+utf16`: tagged per string. Recorded but not yet supported by
    /// the adapter generator.
    Latin1Utf16,
}

impl StringEncoding {
    /// Alignment and bytes per unit of a string's data.
    pub fn unit_size(self) -> u32 {
        match self {
            StringEncoding::Utf8 => 1,
            StringEncoding::Utf16 | StringEncoding::Latin1Utf16 => 2,
        }
    }
}

/// Whether a function is being lifted (exported from a component) or lowered
/// (imported into one). This changes where an indirect return pointer goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Lift,
    Lower,
}

/// The core signature of a component function after flattening.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlatSignature {
    pub params: Vec<CoreType>,
    pub results: Vec<CoreType>,
    /// Params didn't fit in `MAX_FLAT_PARAMS` and are passed via one pointer.
    pub params_indirect: bool,
    /// Results didn't fit in `MAX_FLAT_RESULTS` and are passed via memory.
    pub results_indirect: bool,
}

/// `flatten_functype` from the spec, synchronous form.
pub fn flatten_func(params: &[ValType], results: &[ValType], dir: Direction) -> FlatSignature {
    let mut fp: Vec<CoreType> = params.iter().flat_map(ValType::flatten).collect();
    let mut fr: Vec<CoreType> = results.iter().flat_map(ValType::flatten).collect();
    let params_indirect = fp.len() > MAX_FLAT_PARAMS;
    if params_indirect {
        fp = vec![CoreType::I32];
    }
    let results_indirect = fr.len() > MAX_FLAT_RESULTS;
    if results_indirect {
        match dir {
            Direction::Lift => fr = vec![CoreType::I32],
            Direction::Lower => {
                fp.push(CoreType::I32);
                fr.clear();
            }
        }
    }
    FlatSignature {
        params: fp,
        results: fr,
        params_indirect,
        results_indirect,
    }
}

#[cfg(test)]
mod tests {
    use super::CoreType::*;
    use super::*;

    #[test]
    fn primitive_layout() {
        assert_eq!((ValType::U8.size(), ValType::U8.alignment()), (1, 1));
        assert_eq!((ValType::U64.size(), ValType::U64.alignment()), (8, 8));
        assert_eq!(
            (ValType::String.size(), ValType::String.alignment()),
            (8, 4)
        );
    }

    #[test]
    fn record_padding() {
        // record { a: u8, b: u32, c: u16 } -> 0:a, 4:b, 8:c, size 12, align 4
        let r = ValType::Record(vec![ValType::U8, ValType::U32, ValType::U16]);
        assert_eq!((r.size(), r.alignment()), (12, 4));
    }

    #[test]
    fn option_and_result_layout() {
        let o = ValType::Option(Box::new(ValType::U64));
        assert_eq!((o.size(), o.alignment()), (16, 8));
        assert_eq!(o.flatten(), vec![I32, I64]);

        let r = ValType::Result {
            ok: Some(Box::new(ValType::F32)),
            err: Some(Box::new(ValType::U32)),
        };
        assert_eq!(r.flatten(), vec![I32, I32]); // join(f32, i32) = i32

        let r = ValType::Result {
            ok: Some(Box::new(ValType::F64)),
            err: Some(Box::new(ValType::U32)),
        };
        assert_eq!(r.flatten(), vec![I32, I64]); // join(f64, i32) = i64
    }

    #[test]
    fn string_return_is_indirect() {
        let lower = flatten_func(&[ValType::String], &[ValType::String], Direction::Lower);
        assert_eq!(lower.params, vec![I32, I32, I32]);
        assert!(lower.results.is_empty());
        let lift = flatten_func(&[ValType::String], &[ValType::String], Direction::Lift);
        assert_eq!(lift.params, vec![I32, I32]);
        assert_eq!(lift.results, vec![I32]);
    }

    #[test]
    fn many_params_spill() {
        let ps = vec![ValType::U32; 17];
        let sig = flatten_func(&ps, &[], Direction::Lift);
        assert!(sig.params_indirect);
        assert_eq!(sig.params, vec![I32]);
    }

    #[test]
    fn plain_bytes() {
        assert!(ValType::List(Box::new(ValType::U8)).needs_memory());
        assert!(ValType::Record(vec![ValType::F32, ValType::U16]).is_plain_bytes());
        assert!(!ValType::Record(vec![ValType::String]).is_plain_bytes());
    }
}
