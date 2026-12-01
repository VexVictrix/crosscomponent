//! Type-driven fused adapter generator (docs/DESIGN.md §5.1).
//!
//! An adapter is one core function between a caller and a callee that have
//! separate linear memories. Memory 0 is the caller's and memory 1 is the
//! callee's. Values move as follows:
//!
//! - **Flat values with no pointers** pass through unchanged. Both sides use
//!   the same canonical ABI, so their flat representations are identical.
//! - **Pointers** (`string` / `list` ptr+len pairs) are rewritten: allocate in
//!   the destination with its `realloc`, `memory.copy` the raw bytes, then
//!   fix up any nested pointers *in place in the destination copy*. The copy
//!   still holds the source addresses, so the fix-up knows where to read from.
//! - **Spilled params/results** (more than 16 flat params, more than 1 flat
//!   result) are one raw copy of the tuple, then the same in-place fix-up.
//!
//! Two caller ABIs are supported:
//! - [`CallerAbi::Flat`]: the caller is a guest using the canonical *lowered*
//!   signature (guest → guest).
//! - [`CallerAbi::Memory`]: the caller is the Rust host. The adapter has the
//!   fixed signature `(args_ptr, results_ptr)`, where both point to tuples in
//!   canonical layout in the host's memory. One signature for every host →
//!   guest call means the host needs no per-signature trampolines.

use std::collections::HashMap;

use wasm_encoder::{
    BlockType, CodeSection, EntityType, ExportKind, ExportSection, Function, FunctionSection,
    ImportSection, Instruction as I, MemArg, MemoryType, Module, TypeSection,
};

use crate::shared::abi::{
    CoreType, Direction, StringEncoding, ValType, discriminant_size, flatten_func, record_offsets,
    variant_payload_offset,
};
use crate::shared::error::{Error, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallerAbi {
    Flat,
    Memory,
}

/// Who is being called.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CalleeAbi {
    /// A guest's lifted core function (canonical *lifted* signature).
    Lifted,
    /// A Rust host function, reached through the host dispatcher
    /// `CalleeFunc: (func_id, args_ptr, results_ptr) -> status`, with
    /// `CalleePostReturn: (func_id) -> ()` once the results have been copied.
    /// Args and results are canonical-layout tuples in host memory
    /// (memory 1), allocated with `CalleeRealloc` (the host allocator).
    /// A non-zero status means the host function failed: the adapter traps
    /// (the runtime keeps the host's error to report).
    Host { func_id: u32 },
    /// An *async* Rust host function, reached through a JSPI `Suspending`
    /// import `CalleeFunc: (func_id, args_ptr, results_ptr) -> token`. The
    /// guest's stack suspends until the host future completes. On resumption
    /// the adapter calls `Reenter(token) -> status` to make that store
    /// current again before touching any host state, and traps if the status
    /// is non-zero.
    HostAsync { func_id: u32 },
}

#[derive(Clone, Debug)]
pub struct AdapterSpec<'a> {
    pub params: &'a [ValType],
    pub results: &'a [ValType],
    pub caller: CallerAbi,
    pub callee: CalleeAbi,
    pub callee_post_return: bool,
    /// String encodings of each side. The Rust host is always UTF-8.
    pub caller_encoding: StringEncoding,
    pub callee_encoding: StringEncoding,
    /// Store-wide resource type id for each `Own(i)` / `Borrow(i)` index
    /// appearing in `params` / `results`.
    pub resource_types: &'a [u32],
    /// Store-wide handle table ids of each side.
    pub caller_table: u32,
    pub callee_table: u32,
}

/// An import the adapter module needs. Each is imported as
/// `(module(), field())`, and the runtime supplies them by kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AdapterImport {
    CallerMemory,
    CalleeMemory,
    CalleeFunc,
    CalleeRealloc,
    CallerRealloc,
    CalleePostReturn,
    /// `(from_table, to_table, type, handle) -> handle`: move an `own` handle.
    ResourceTransfer,
    /// `(from_table, to_table, type, handle) -> handle_or_rep`: lend a `borrow`.
    ResourceBorrow,
    /// `() -> ()`: open / close a call scope that tracks lent borrows.
    CallEnter,
    CallExit,
    /// `(token) -> status`: after an async host call resumes, restore its
    /// store; non-zero if the host function failed.
    Reenter,
}

impl AdapterImport {
    pub fn module(self) -> &'static str {
        match self {
            Self::CallerMemory | Self::CallerRealloc => "caller",
            Self::ResourceTransfer
            | Self::ResourceBorrow
            | Self::CallEnter
            | Self::CallExit
            | Self::Reenter => "rt",
            _ => "callee",
        }
    }
    pub fn field(self) -> &'static str {
        match self {
            Self::CallerMemory | Self::CalleeMemory => "memory",
            Self::CalleeFunc => "func",
            Self::CalleeRealloc | Self::CallerRealloc => "realloc",
            Self::CalleePostReturn => "post_return",
            Self::ResourceTransfer => "transfer",
            Self::ResourceBorrow => "borrow",
            Self::CallEnter => "enter",
            Self::CallExit => "exit",
            Self::Reenter => "reenter",
        }
    }
}

pub const ADAPTER_EXPORT: &str = "adapter";

#[derive(Debug)]
pub struct AdapterModule {
    pub wasm: Vec<u8>,
    pub imports: Vec<AdapterImport>,
    /// The adapter's core signature.
    pub params: Vec<CoreType>,
    pub results: Vec<CoreType>,
}

const CALLER_MEM: u32 = 0;
const CALLEE_MEM: u32 = 1;

/// Contains `string` / `list` (needs memory and realloc).
fn has_pointers(t: &ValType) -> bool {
    if let Some(d) = t.desugar() {
        return has_pointers(&d);
    }
    match t {
        ValType::String | ValType::List(_) => true,
        ValType::Record(fs) => fs.iter().any(has_pointers),
        ValType::Variant(cs) => cs.iter().flatten().any(has_pointers),
        _ => false,
    }
}

fn has_kind(t: &ValType, own: bool) -> bool {
    if let Some(d) = t.desugar() {
        return has_kind(&d, own);
    }
    match t {
        ValType::Own(_) => own,
        ValType::Borrow(_) => !own,
        ValType::List(e) => has_kind(e, own),
        ValType::Record(fs) => fs.iter().any(|f| has_kind(f, own)),
        ValType::Variant(cs) => cs.iter().flatten().any(|c| has_kind(c, own)),
        _ => false,
    }
}

/// Contains anything the adapter must rewrite: pointers or handles.
fn needs_rewrite(t: &ValType) -> bool {
    has_pointers(t) || has_kind(t, true) || has_kind(t, false)
}

fn wt(t: CoreType) -> wasm_encoder::ValType {
    match t {
        CoreType::I32 => wasm_encoder::ValType::I32,
        CoreType::I64 => wasm_encoder::ValType::I64,
        CoreType::F32 => wasm_encoder::ValType::F32,
        CoreType::F64 => wasm_encoder::ValType::F64,
    }
}

/// Which way a value is moving.
#[derive(Clone, Copy)]
struct Dir {
    src_mem: u32,
    dst_mem: u32,
    realloc: u32,
    src_enc: StringEncoding,
    dst_enc: StringEncoding,
    src_table: u32,
    dst_table: u32,
}

#[derive(Clone, Copy)]
struct Slot {
    local: u32,
    ty: CoreType,
}

struct Gen {
    ins: Vec<I<'static>>,
    nparams: u32,
    locals: Vec<CoreType>,
    resource_types: Vec<u32>,
    transfer: u32,
    borrow: u32,
}

impl Gen {
    fn local(&mut self, t: CoreType) -> u32 {
        self.locals.push(t);
        self.nparams + self.locals.len() as u32 - 1
    }
    fn e(&mut self, i: I<'static>) {
        self.ins.push(i);
    }
    fn mem(mem: u32, off: u32, align_log2: u32) -> MemArg {
        MemArg {
            offset: off as u64,
            align: align_log2,
            target: wasm_encoder::MemArgTarget::Memory(mem),
            ordering: None,
        }
    }

    /// Push a slot's value as an i32. Pointer-ish values may sit in an i64
    /// slot after variant joining.
    fn get_i32(&mut self, s: Slot) {
        self.e(I::LocalGet(s.local));
        if s.ty == CoreType::I64 {
            self.e(I::I32WrapI64);
        }
    }
    fn set_from_i32(&mut self, s: Slot) {
        if s.ty == CoreType::I64 {
            self.e(I::I64ExtendI32U);
        }
        self.e(I::LocalSet(s.local));
    }

    /// Copy `len` elements of `elem` from `src_mem[ptr]` to a fresh
    /// allocation in `dst_mem`, fixing up nested pointers. Returns the local
    /// holding the new pointer.
    fn copy_buf(&mut self, dir: Dir, ptr: u32, len: u32, elem: &ValType) -> Result<u32> {
        let size = elem.size();
        let bytes = self.local(CoreType::I32);
        if size == 1 {
            self.e(I::LocalGet(len));
        } else {
            // Trap if len * size overflows u32.
            self.e(I::LocalGet(len));
            self.e(I::I32Const((u32::MAX / size) as i32));
            self.e(I::I32GtU);
            self.e(I::If(BlockType::Empty));
            self.e(I::Unreachable);
            self.e(I::End);
            self.e(I::LocalGet(len));
            self.e(I::I32Const(size as i32));
            self.e(I::I32Mul);
        }
        self.e(I::LocalSet(bytes));

        let new = self.local(CoreType::I32);
        self.e(I::I32Const(0));
        self.e(I::I32Const(0));
        self.e(I::I32Const(elem.alignment() as i32));
        self.e(I::LocalGet(bytes));
        self.e(I::Call(dir.realloc));
        self.e(I::LocalSet(new));

        self.e(I::LocalGet(new));
        self.e(I::LocalGet(ptr));
        self.e(I::LocalGet(bytes));
        self.e(I::MemoryCopy {
            dst_mem: dir.dst_mem,
            src_mem: dir.src_mem,
        });

        if needs_rewrite(elem) {
            // for i in 0..len { fixup(elem, new + i*size) }
            let i = self.local(CoreType::I32);
            let base = self.local(CoreType::I32);
            self.e(I::I32Const(0));
            self.e(I::LocalSet(i));
            self.e(I::Block(BlockType::Empty));
            self.e(I::Loop(BlockType::Empty));
            self.e(I::LocalGet(i));
            self.e(I::LocalGet(len));
            self.e(I::I32GeU);
            self.e(I::BrIf(1));
            self.e(I::LocalGet(new));
            self.e(I::LocalGet(i));
            self.e(I::I32Const(size as i32));
            self.e(I::I32Mul);
            self.e(I::I32Add);
            self.e(I::LocalSet(base));
            self.fixup_mem(dir, elem, base, 0)?;
            self.e(I::LocalGet(i));
            self.e(I::I32Const(1));
            self.e(I::I32Add);
            self.e(I::LocalSet(i));
            self.e(I::Br(0));
            self.e(I::End);
            self.e(I::End);
        }
        Ok(new)
    }

    /// Rewrite the handle in local `v`: move it (own) or lend it (borrow)
    /// from the source side's table to the destination's.
    fn handle(&mut self, dir: Dir, own: bool, r: u32, v: u32) -> Result<()> {
        let ty = *self
            .resource_types
            .get(r as usize)
            .ok_or_else(|| Error::InvalidComponent(format!("no resource type for table {r}")))?;
        if ty == u32::MAX {
            return Err(Error::InvalidComponent(format!(
                "resource table {r} has no concrete type"
            )));
        }
        self.e(I::I32Const(dir.src_table as i32));
        self.e(I::I32Const(dir.dst_table as i32));
        self.e(I::I32Const(ty as i32));
        self.e(I::LocalGet(v));
        self.e(I::Call(if own { self.transfer } else { self.borrow }));
        self.e(I::LocalSet(v));
        Ok(())
    }

    /// Copy a string or list. Returns the new pointer, plus a new length when
    /// transcoding changed it.
    fn copy_any(
        &mut self,
        dir: Dir,
        ty: &ValType,
        elem: &ValType,
        ptr: u32,
        len: u32,
    ) -> Result<(u32, Option<u32>)> {
        if !matches!(ty, ValType::String) {
            return Ok((self.copy_buf(dir, ptr, len, elem)?, None));
        }
        use StringEncoding::*;
        match (dir.src_enc, dir.dst_enc) {
            (Latin1Utf16, _) | (_, Latin1Utf16) => {
                Err(Error::Unimplemented("latin1+utf16 string encoding"))
            }
            (Utf8, Utf8) => Ok((self.copy_buf(dir, ptr, len, &ValType::U8)?, None)),
            (Utf16, Utf16) => Ok((self.copy_buf(dir, ptr, len, &ValType::U16)?, None)),
            (Utf8, Utf16) => self.utf8_to_utf16(dir, ptr, len).map(|(p, l)| (p, Some(l))),
            (Utf16, Utf8) => self.utf16_to_utf8(dir, ptr, len).map(|(p, l)| (p, Some(l))),
        }
    }

    fn trap_if_len_over(&mut self, len: u32, max: u32) {
        self.e(I::LocalGet(len));
        self.e(I::I32Const(max as i32));
        self.e(I::I32GtU);
        self.e(I::If(BlockType::Empty));
        self.e(I::Unreachable);
        self.e(I::End);
    }

    /// `new = realloc(old, old_size, align, new_size)` when `new_size != old_size`.
    fn shrink(&mut self, dir: Dir, new: u32, cap: u32, align: u32, size: u32) {
        self.e(I::LocalGet(size));
        self.e(I::LocalGet(cap));
        self.e(I::I32Ne);
        self.e(I::If(BlockType::Empty));
        self.e(I::LocalGet(new));
        self.e(I::LocalGet(cap));
        self.e(I::I32Const(align as i32));
        self.e(I::LocalGet(size));
        self.e(I::Call(dir.realloc));
        self.e(I::LocalSet(new));
        self.e(I::End);
    }

    fn alloc_into(&mut self, dir: Dir, align: u32, size: u32) -> u32 {
        let new = self.local(CoreType::I32);
        self.e(I::I32Const(0));
        self.e(I::I32Const(0));
        self.e(I::I32Const(align as i32));
        self.e(I::LocalGet(size));
        self.e(I::Call(dir.realloc));
        self.e(I::LocalSet(new));
        new
    }

    /// `local = local + k`
    fn bump(&mut self, local: u32, k: i32) {
        self.e(I::LocalGet(local));
        self.e(I::I32Const(k));
        self.e(I::I32Add);
        self.e(I::LocalSet(local));
    }

    /// Push `src_mem[base + idx + k]` (a continuation byte) masked to 6 bits.
    fn cont_byte(&mut self, dir: Dir, base: u32, idx: u32, k: u32) {
        self.e(I::LocalGet(base));
        self.e(I::LocalGet(idx));
        self.e(I::I32Add);
        self.e(I::I32Load8U(Self::mem(dir.src_mem, k, 0)));
        self.e(I::I32Const(0x3F));
        self.e(I::I32And);
    }

    /// UTF-8 → UTF-16. Every UTF-8 sequence yields at most as many code
    /// units as it has bytes, so `2 * len` bytes is enough.
    fn utf8_to_utf16(&mut self, dir: Dir, p: u32, n: u32) -> Result<(u32, u32)> {
        use CoreType::I32;
        self.trap_if_len_over(n, i32::MAX as u32);
        let cap = self.local(I32);
        self.e(I::LocalGet(n));
        self.e(I::I32Const(1));
        self.e(I::I32Shl);
        self.e(I::LocalSet(cap));
        let new = self.alloc_into(dir, 2, cap);
        let (i, j, b0, cp, at) = (
            self.local(I32),
            self.local(I32),
            self.local(I32),
            self.local(I32),
            self.local(I32),
        );
        // Explicit zeroing: this code may run inside a list-element loop.
        for l in [i, j] {
            self.e(I::I32Const(0));
            self.e(I::LocalSet(l));
        }

        self.e(I::Block(BlockType::Empty));
        self.e(I::Loop(BlockType::Empty));
        self.e(I::LocalGet(i));
        self.e(I::LocalGet(n));
        self.e(I::I32GeU);
        self.e(I::BrIf(1));
        self.e(I::LocalGet(p));
        self.e(I::LocalGet(i));
        self.e(I::I32Add);
        self.e(I::I32Load8U(Self::mem(dir.src_mem, 0, 0)));
        self.e(I::LocalSet(b0));

        // Decode one scalar value into cp.
        self.e(I::LocalGet(b0));
        self.e(I::I32Const(0x80));
        self.e(I::I32LtU);
        self.e(I::If(BlockType::Empty));
        {
            self.e(I::LocalGet(b0));
            self.e(I::LocalSet(cp));
            self.bump(i, 1);
        }
        self.e(I::Else);
        self.e(I::LocalGet(b0));
        self.e(I::I32Const(0xE0));
        self.e(I::I32LtU);
        self.e(I::If(BlockType::Empty));
        {
            self.e(I::LocalGet(b0));
            self.e(I::I32Const(0x1F));
            self.e(I::I32And);
            self.e(I::I32Const(6));
            self.e(I::I32Shl);
            self.cont_byte(dir, p, i, 1);
            self.e(I::I32Or);
            self.e(I::LocalSet(cp));
            self.bump(i, 2);
        }
        self.e(I::Else);
        self.e(I::LocalGet(b0));
        self.e(I::I32Const(0xF0));
        self.e(I::I32LtU);
        self.e(I::If(BlockType::Empty));
        {
            self.e(I::LocalGet(b0));
            self.e(I::I32Const(0x0F));
            self.e(I::I32And);
            self.e(I::I32Const(12));
            self.e(I::I32Shl);
            self.cont_byte(dir, p, i, 1);
            self.e(I::I32Const(6));
            self.e(I::I32Shl);
            self.e(I::I32Or);
            self.cont_byte(dir, p, i, 2);
            self.e(I::I32Or);
            self.e(I::LocalSet(cp));
            self.bump(i, 3);
        }
        self.e(I::Else);
        {
            self.e(I::LocalGet(b0));
            self.e(I::I32Const(0x07));
            self.e(I::I32And);
            self.e(I::I32Const(18));
            self.e(I::I32Shl);
            self.cont_byte(dir, p, i, 1);
            self.e(I::I32Const(12));
            self.e(I::I32Shl);
            self.e(I::I32Or);
            self.cont_byte(dir, p, i, 2);
            self.e(I::I32Const(6));
            self.e(I::I32Shl);
            self.e(I::I32Or);
            self.cont_byte(dir, p, i, 3);
            self.e(I::I32Or);
            self.e(I::LocalSet(cp));
            self.bump(i, 4);
        }
        self.e(I::End);
        self.e(I::End);
        self.e(I::End);

        // at = new + j * 2
        self.e(I::LocalGet(new));
        self.e(I::LocalGet(j));
        self.e(I::I32Const(1));
        self.e(I::I32Shl);
        self.e(I::I32Add);
        self.e(I::LocalSet(at));

        // Encode cp as one or two code units.
        self.e(I::LocalGet(cp));
        self.e(I::I32Const(0x10000));
        self.e(I::I32LtU);
        self.e(I::If(BlockType::Empty));
        {
            self.e(I::LocalGet(at));
            self.e(I::LocalGet(cp));
            self.e(I::I32Store16(Self::mem(dir.dst_mem, 0, 1)));
            self.bump(j, 1);
        }
        self.e(I::Else);
        {
            self.e(I::LocalGet(cp));
            self.e(I::I32Const(0x10000));
            self.e(I::I32Sub);
            self.e(I::LocalSet(cp));
            self.e(I::LocalGet(at));
            self.e(I::LocalGet(cp));
            self.e(I::I32Const(10));
            self.e(I::I32ShrU);
            self.e(I::I32Const(0xD800));
            self.e(I::I32Or);
            self.e(I::I32Store16(Self::mem(dir.dst_mem, 0, 1)));
            self.e(I::LocalGet(at));
            self.e(I::LocalGet(cp));
            self.e(I::I32Const(0x3FF));
            self.e(I::I32And);
            self.e(I::I32Const(0xDC00));
            self.e(I::I32Or);
            self.e(I::I32Store16(Self::mem(dir.dst_mem, 2, 1)));
            self.bump(j, 2);
        }
        self.e(I::End);
        self.e(I::Br(0));
        self.e(I::End);
        self.e(I::End);

        let bytes = self.local(I32);
        self.e(I::LocalGet(j));
        self.e(I::I32Const(1));
        self.e(I::I32Shl);
        self.e(I::LocalSet(bytes));
        self.shrink(dir, new, cap, 2, bytes);
        Ok((new, j))
    }

    /// UTF-16 → UTF-8. One code unit encodes to at most 3 bytes (a surrogate
    /// pair, 2 units, to 4), so `3 * len` bytes is enough. Unpaired
    /// surrogates become U+FFFD.
    fn utf16_to_utf8(&mut self, dir: Dir, p: u32, n: u32) -> Result<(u32, u32)> {
        use CoreType::I32;
        self.trap_if_len_over(n, u32::MAX / 3);
        let cap = self.local(I32);
        self.e(I::LocalGet(n));
        self.e(I::I32Const(3));
        self.e(I::I32Mul);
        self.e(I::LocalSet(cap));
        let new = self.alloc_into(dir, 1, cap);
        let (i, j, u, lo, cp, at) = (
            self.local(I32),
            self.local(I32),
            self.local(I32),
            self.local(I32),
            self.local(I32),
            self.local(I32),
        );
        for l in [i, j] {
            self.e(I::I32Const(0));
            self.e(I::LocalSet(l));
        }
        let load_unit = |g: &mut Self, idx: u32, into: u32| {
            g.e(I::LocalGet(p));
            g.e(I::LocalGet(idx));
            g.e(I::I32Const(1));
            g.e(I::I32Shl);
            g.e(I::I32Add);
            g.e(I::I32Load16U(Self::mem(dir.src_mem, 0, 1)));
            g.e(I::LocalSet(into));
        };
        // store8 dst[at + k] = value on stack built by `f`
        let put = |g: &mut Self, k: u32, f: &dyn Fn(&mut Self)| {
            g.e(I::LocalGet(at));
            f(g);
            g.e(I::I32Store8(Self::mem(dir.dst_mem, k, 0)));
        };
        let lead = |g: &mut Self, shift: i32, tag: i32| {
            g.e(I::LocalGet(cp));
            if shift > 0 {
                g.e(I::I32Const(shift));
                g.e(I::I32ShrU);
            }
            g.e(I::I32Const(tag));
            g.e(I::I32Or);
        };
        let cont = |g: &mut Self, shift: i32| {
            g.e(I::LocalGet(cp));
            if shift > 0 {
                g.e(I::I32Const(shift));
                g.e(I::I32ShrU);
            }
            g.e(I::I32Const(0x3F));
            g.e(I::I32And);
            g.e(I::I32Const(0x80));
            g.e(I::I32Or);
        };

        self.e(I::Block(BlockType::Empty));
        self.e(I::Loop(BlockType::Empty));
        self.e(I::LocalGet(i));
        self.e(I::LocalGet(n));
        self.e(I::I32GeU);
        self.e(I::BrIf(1));
        load_unit(self, i, u);
        self.bump(i, 1);
        self.e(I::LocalGet(u));
        self.e(I::LocalSet(cp));

        // Surrogates: pair them up, or replace with U+FFFD.
        self.e(I::LocalGet(u));
        self.e(I::I32Const(0xF800));
        self.e(I::I32And);
        self.e(I::I32Const(0xD800));
        self.e(I::I32Eq);
        self.e(I::If(BlockType::Empty));
        {
            self.e(I::I32Const(0xFFFD));
            self.e(I::LocalSet(cp));
            // high surrogate followed by a low one?
            self.e(I::LocalGet(u));
            self.e(I::I32Const(0xFC00));
            self.e(I::I32And);
            self.e(I::I32Const(0xD800));
            self.e(I::I32Eq);
            self.e(I::LocalGet(i));
            self.e(I::LocalGet(n));
            self.e(I::I32LtU);
            self.e(I::I32And);
            self.e(I::If(BlockType::Empty));
            {
                load_unit(self, i, lo);
                self.e(I::LocalGet(lo));
                self.e(I::I32Const(0xFC00));
                self.e(I::I32And);
                self.e(I::I32Const(0xDC00));
                self.e(I::I32Eq);
                self.e(I::If(BlockType::Empty));
                {
                    // cp = 0x10000 + ((u - 0xD800) << 10) + (lo - 0xDC00)
                    self.e(I::LocalGet(u));
                    self.e(I::I32Const(0xD800));
                    self.e(I::I32Sub);
                    self.e(I::I32Const(10));
                    self.e(I::I32Shl);
                    self.e(I::LocalGet(lo));
                    self.e(I::I32Const(0xDC00));
                    self.e(I::I32Sub);
                    self.e(I::I32Add);
                    self.e(I::I32Const(0x10000));
                    self.e(I::I32Add);
                    self.e(I::LocalSet(cp));
                    self.bump(i, 1);
                }
                self.e(I::End);
            }
            self.e(I::End);
        }
        self.e(I::End);

        // at = new + j
        self.e(I::LocalGet(new));
        self.e(I::LocalGet(j));
        self.e(I::I32Add);
        self.e(I::LocalSet(at));

        self.e(I::LocalGet(cp));
        self.e(I::I32Const(0x80));
        self.e(I::I32LtU);
        self.e(I::If(BlockType::Empty));
        {
            put(self, 0, &|g| g.e(I::LocalGet(cp)));
            self.bump(j, 1);
        }
        self.e(I::Else);
        self.e(I::LocalGet(cp));
        self.e(I::I32Const(0x800));
        self.e(I::I32LtU);
        self.e(I::If(BlockType::Empty));
        {
            put(self, 0, &|g| lead(g, 6, 0xC0));
            put(self, 1, &|g| cont(g, 0));
            self.bump(j, 2);
        }
        self.e(I::Else);
        self.e(I::LocalGet(cp));
        self.e(I::I32Const(0x10000));
        self.e(I::I32LtU);
        self.e(I::If(BlockType::Empty));
        {
            put(self, 0, &|g| lead(g, 12, 0xE0));
            put(self, 1, &|g| cont(g, 6));
            put(self, 2, &|g| cont(g, 0));
            self.bump(j, 3);
        }
        self.e(I::Else);
        {
            put(self, 0, &|g| lead(g, 18, 0xF0));
            put(self, 1, &|g| cont(g, 12));
            put(self, 2, &|g| cont(g, 6));
            put(self, 3, &|g| cont(g, 0));
            self.bump(j, 4);
        }
        self.e(I::End);
        self.e(I::End);
        self.e(I::End);
        self.e(I::Br(0));
        self.e(I::End);
        self.e(I::End);

        self.shrink(dir, new, cap, 1, j);
        Ok((new, j))
    }

    /// `dst_mem[addr + off]` holds a raw copy of a `ty` value from `src_mem`.
    /// Rewrite every pointer inside it to point at fresh copies in `dst_mem`.
    fn fixup_mem(&mut self, dir: Dir, ty: &ValType, addr: u32, off: u32) -> Result<()> {
        if !needs_rewrite(ty) {
            return Ok(());
        }
        if let Some(d) = ty.desugar() {
            return self.fixup_mem(dir, &d, addr, off);
        }
        match ty {
            ValType::String | ValType::List(_) => {
                let elem = match ty {
                    ValType::List(e) => (**e).clone(),
                    _ => ValType::U8,
                };
                let (ptr, len) = (self.local(CoreType::I32), self.local(CoreType::I32));
                self.e(I::LocalGet(addr));
                self.e(I::I32Load(Self::mem(dir.dst_mem, off, 2)));
                self.e(I::LocalSet(ptr));
                self.e(I::LocalGet(addr));
                self.e(I::I32Load(Self::mem(dir.dst_mem, off + 4, 2)));
                self.e(I::LocalSet(len));
                let (new, new_len) = self.copy_any(dir, ty, &elem, ptr, len)?;
                self.e(I::LocalGet(addr));
                self.e(I::LocalGet(new));
                self.e(I::I32Store(Self::mem(dir.dst_mem, off, 2)));
                if let Some(nl) = new_len {
                    self.e(I::LocalGet(addr));
                    self.e(I::LocalGet(nl));
                    self.e(I::I32Store(Self::mem(dir.dst_mem, off + 4, 2)));
                }
            }
            ValType::Record(fields) => {
                for (f, o) in fields.iter().zip(record_offsets(fields)) {
                    self.fixup_mem(dir, f, addr, off + o)?;
                }
            }
            ValType::Variant(cases) => {
                let disc = self.local(CoreType::I32);
                self.e(I::LocalGet(addr));
                self.e(match discriminant_size(cases.len()) {
                    1 => I::I32Load8U(Self::mem(dir.dst_mem, off, 0)),
                    2 => I::I32Load16U(Self::mem(dir.dst_mem, off, 1)),
                    _ => I::I32Load(Self::mem(dir.dst_mem, off, 2)),
                });
                self.e(I::LocalSet(disc));
                let poff = off + variant_payload_offset(cases);
                for (i, case) in cases.iter().enumerate() {
                    let Some(case) = case.as_ref().filter(|c| needs_rewrite(c)) else {
                        continue;
                    };
                    self.e(I::LocalGet(disc));
                    self.e(I::I32Const(i as i32));
                    self.e(I::I32Eq);
                    self.e(I::If(BlockType::Empty));
                    self.fixup_mem(dir, case, addr, poff)?;
                    self.e(I::End);
                }
            }
            ValType::Own(r) | ValType::Borrow(r) => {
                let v = self.local(CoreType::I32);
                self.e(I::LocalGet(addr));
                self.e(I::I32Load(Self::mem(dir.dst_mem, off, 2)));
                self.e(I::LocalSet(v));
                self.handle(dir, matches!(ty, ValType::Own(_)), *r, v)?;
                self.e(I::LocalGet(addr));
                self.e(I::LocalGet(v));
                self.e(I::I32Store(Self::mem(dir.dst_mem, off, 2)));
            }
            _ => {}
        }
        Ok(())
    }

    /// `slots` hold the flat representation of a `ty` value whose pointers
    /// refer to `src_mem`. Rewrite those pointers in place.
    fn rewrite_flat(&mut self, dir: Dir, ty: &ValType, slots: &[Slot]) -> Result<()> {
        if !needs_rewrite(ty) {
            return Ok(());
        }
        if let Some(d) = ty.desugar() {
            return self.rewrite_flat(dir, &d, slots);
        }
        match ty {
            ValType::String | ValType::List(_) => {
                let elem = match ty {
                    ValType::List(e) => (**e).clone(),
                    _ => ValType::U8,
                };
                let (ptr, len) = (self.local(CoreType::I32), self.local(CoreType::I32));
                self.get_i32(slots[0]);
                self.e(I::LocalSet(ptr));
                self.get_i32(slots[1]);
                self.e(I::LocalSet(len));
                let (new, new_len) = self.copy_any(dir, ty, &elem, ptr, len)?;
                self.e(I::LocalGet(new));
                self.set_from_i32(slots[0]);
                if let Some(nl) = new_len {
                    self.e(I::LocalGet(nl));
                    self.set_from_i32(slots[1]);
                }
            }
            ValType::Record(fields) => {
                let mut at = 0;
                for f in fields {
                    let n = f.flatten().len();
                    self.rewrite_flat(dir, f, &slots[at..at + n])?;
                    at += n;
                }
            }
            ValType::Variant(cases) => {
                let payload = &slots[1..];
                for (i, case) in cases.iter().enumerate() {
                    let Some(case) = case.as_ref().filter(|c| needs_rewrite(c)) else {
                        continue;
                    };
                    self.get_i32(slots[0]);
                    self.e(I::I32Const(i as i32));
                    self.e(I::I32Eq);
                    self.e(I::If(BlockType::Empty));
                    let n = case.flatten().len();
                    self.rewrite_flat(dir, case, &payload[..n])?;
                    self.e(I::End);
                }
            }
            ValType::Own(r) | ValType::Borrow(r) => {
                let v = self.local(CoreType::I32);
                self.get_i32(slots[0]);
                self.e(I::LocalSet(v));
                self.handle(dir, matches!(ty, ValType::Own(_)), *r, v)?;
                self.e(I::LocalGet(v));
                self.set_from_i32(slots[0]);
            }
            _ => {}
        }
        Ok(())
    }

    /// Load a `ty` value from `mem[addr + off]` into fresh locals in its flat
    /// form, applying the canonical ABI's variant joining coercions.
    fn load_flat(&mut self, mem: u32, ty: &ValType, addr: u32, off: u32) -> Result<Vec<Slot>> {
        if let Some(d) = ty.desugar() {
            return self.load_flat(mem, &d, addr, off);
        }
        let scalar = |g: &mut Self, ins: I<'static>, t: CoreType| {
            let l = g.local(t);
            g.e(I::LocalGet(addr));
            g.e(ins);
            g.e(I::LocalSet(l));
            vec![Slot { local: l, ty: t }]
        };
        let m = |align| Self::mem(mem, off, align);
        Ok(match ty {
            ValType::Bool | ValType::U8 => scalar(self, I::I32Load8U(m(0)), CoreType::I32),
            ValType::S8 => scalar(self, I::I32Load8S(m(0)), CoreType::I32),
            ValType::U16 => scalar(self, I::I32Load16U(m(1)), CoreType::I32),
            ValType::S16 => scalar(self, I::I32Load16S(m(1)), CoreType::I32),
            ValType::U32 | ValType::S32 | ValType::Char | ValType::Own(_) | ValType::Borrow(_) => {
                scalar(self, I::I32Load(m(2)), CoreType::I32)
            }
            ValType::U64 | ValType::S64 => scalar(self, I::I64Load(m(3)), CoreType::I64),
            ValType::F32 => scalar(self, I::F32Load(m(2)), CoreType::F32),
            ValType::F64 => scalar(self, I::F64Load(m(3)), CoreType::F64),
            ValType::Flags(0) => vec![],
            ValType::Flags(n) => match n {
                1..=8 => scalar(self, I::I32Load8U(m(0)), CoreType::I32),
                9..=16 => scalar(self, I::I32Load16U(m(1)), CoreType::I32),
                _ => scalar(self, I::I32Load(m(2)), CoreType::I32),
            },
            ValType::String | ValType::List(_) => {
                let mut v = scalar(self, I::I32Load(m(2)), CoreType::I32);
                v.extend(scalar(
                    self,
                    I::I32Load(Self::mem(mem, off + 4, 2)),
                    CoreType::I32,
                ));
                v
            }
            ValType::Record(fields) => {
                let mut v = Vec::new();
                for (f, o) in fields.iter().zip(record_offsets(fields)) {
                    v.extend(self.load_flat(mem, f, addr, off + o)?);
                }
                v
            }
            ValType::Variant(cases) => {
                let flat = ty.flatten();
                let slots: Vec<Slot> = flat
                    .iter()
                    .map(|&t| Slot {
                        local: self.local(t),
                        ty: t,
                    })
                    .collect();
                self.e(I::LocalGet(addr));
                self.e(match discriminant_size(cases.len()) {
                    1 => I::I32Load8U(m(0)),
                    2 => I::I32Load16U(m(1)),
                    _ => I::I32Load(m(2)),
                });
                self.e(I::LocalSet(slots[0].local));
                let poff = off + variant_payload_offset(cases);
                for (i, case) in cases.iter().enumerate() {
                    let Some(case) = case else { continue };
                    if case.flatten().is_empty() {
                        continue;
                    }
                    self.e(I::LocalGet(slots[0].local));
                    self.e(I::I32Const(i as i32));
                    self.e(I::I32Eq);
                    self.e(I::If(BlockType::Empty));
                    let vals = self.load_flat(mem, case, addr, poff)?;
                    for (v, dst) in vals.iter().zip(&slots[1..]) {
                        self.e(I::LocalGet(v.local));
                        self.coerce(v.ty, dst.ty);
                        self.e(I::LocalSet(dst.local));
                    }
                    self.e(I::End);
                }
                slots
            }
            ValType::Enum(_) | ValType::Tuple(_) | ValType::Option(_) | ValType::Result { .. } => {
                unreachable!("desugared above")
            }
        })
    }

    /// Variant-join coercion, as in the canonical ABI's `lower_flat_variant`.
    fn coerce(&mut self, from: CoreType, to: CoreType) {
        use CoreType::*;
        match (from, to) {
            (a, b) if a == b => {}
            (I32, I64) => self.e(I::I64ExtendI32U),
            (F32, I32) => self.e(I::I32ReinterpretF32),
            (F32, I64) => {
                self.e(I::I32ReinterpretF32);
                self.e(I::I64ExtendI32U);
            }
            (F64, I64) => self.e(I::I64ReinterpretF64),
            (a, b) => unreachable!("join never produces {a:?} -> {b:?}"),
        }
    }

    /// Store a value from its flat form (`vals`) into `mem[addr + off]`,
    /// undoing the variant-join coercions. Pointers are stored as they are;
    /// rewrite them with `rewrite_flat` first if they must point elsewhere.
    fn store_flat(
        &mut self,
        mem: u32,
        ty: &ValType,
        vals: &[Slot],
        addr: u32,
        off: u32,
    ) -> Result<()> {
        if let Some(d) = ty.desugar() {
            return self.store_flat(mem, &d, vals, addr, off);
        }
        let m = |o: u32, align| Self::mem(mem, off + o, align);
        let st = |g: &mut Self, v: Slot, ins: I<'static>| {
            g.e(I::LocalGet(addr));
            g.e(I::LocalGet(v.local));
            g.e(ins);
        };
        match ty {
            ValType::Bool | ValType::U8 | ValType::S8 => st(self, vals[0], I::I32Store8(m(0, 0))),
            ValType::U16 | ValType::S16 => st(self, vals[0], I::I32Store16(m(0, 1))),
            ValType::U32 | ValType::S32 | ValType::Char | ValType::Own(_) | ValType::Borrow(_) => {
                st(self, vals[0], I::I32Store(m(0, 2)))
            }
            ValType::U64 | ValType::S64 => st(self, vals[0], I::I64Store(m(0, 3))),
            ValType::F32 => st(self, vals[0], I::F32Store(m(0, 2))),
            ValType::F64 => st(self, vals[0], I::F64Store(m(0, 3))),
            ValType::Flags(0) => {}
            ValType::Flags(n) => match n {
                1..=8 => st(self, vals[0], I::I32Store8(m(0, 0))),
                9..=16 => st(self, vals[0], I::I32Store16(m(0, 1))),
                _ => st(self, vals[0], I::I32Store(m(0, 2))),
            },
            ValType::String | ValType::List(_) => {
                st(self, vals[0], I::I32Store(m(0, 2)));
                st(self, vals[1], I::I32Store(m(4, 2)));
            }
            ValType::Record(fields) => {
                let mut at = 0;
                for (f, o) in fields.iter().zip(record_offsets(fields)) {
                    let n = f.flatten().len();
                    self.store_flat(mem, f, &vals[at..at + n], addr, off + o)?;
                    at += n;
                }
            }
            ValType::Variant(cases) => {
                match discriminant_size(cases.len()) {
                    1 => st(self, vals[0], I::I32Store8(m(0, 0))),
                    2 => st(self, vals[0], I::I32Store16(m(0, 1))),
                    _ => st(self, vals[0], I::I32Store(m(0, 2))),
                }
                let poff = off + variant_payload_offset(cases);
                for (i, case) in cases.iter().enumerate() {
                    let Some(case) = case else { continue };
                    let case_flat = case.flatten();
                    if case_flat.is_empty() {
                        continue;
                    }
                    self.e(I::LocalGet(vals[0].local));
                    self.e(I::I32Const(i as i32));
                    self.e(I::I32Eq);
                    self.e(I::If(BlockType::Empty));
                    let mut case_vals = Vec::new();
                    for (&t, src) in case_flat.iter().zip(&vals[1..]) {
                        let l = self.local(t);
                        self.e(I::LocalGet(src.local));
                        self.uncoerce(src.ty, t);
                        self.e(I::LocalSet(l));
                        case_vals.push(Slot { local: l, ty: t });
                    }
                    self.store_flat(mem, case, &case_vals, addr, poff)?;
                    self.e(I::End);
                }
            }
            _ => unreachable!("desugared above"),
        }
        Ok(())
    }

    /// Inverse of [`Self::coerce`], as in the canonical ABI's `lift_flat_variant`.
    fn uncoerce(&mut self, from: CoreType, to: CoreType) {
        use CoreType::*;
        match (from, to) {
            (a, b) if a == b => {}
            (I64, I32) => self.e(I::I32WrapI64),
            (I32, F32) => self.e(I::F32ReinterpretI32),
            (I64, F32) => {
                self.e(I::I32WrapI64);
                self.e(I::F32ReinterpretI32);
            }
            (I64, F64) => self.e(I::F64ReinterpretI64),
            (a, b) => unreachable!("join never produces {b:?} from {a:?}"),
        }
    }

    fn alloc_const(&mut self, realloc: u32, align: u32, size: u32) -> u32 {
        let l = self.local(CoreType::I32);
        self.e(I::I32Const(0));
        self.e(I::I32Const(0));
        self.e(I::I32Const(align as i32));
        self.e(I::I32Const(size as i32));
        self.e(I::Call(realloc));
        self.e(I::LocalSet(l));
        l
    }
}

/// Generate an adapter module for `spec`.
pub fn generate(spec: &AdapterSpec) -> Result<AdapterModule> {
    let callee_sig = flatten_func(spec.params, spec.results, Direction::Lift);
    let lower_sig = flatten_func(spec.params, spec.results, Direction::Lower);
    let params_tuple = ValType::Record(spec.params.to_vec());
    let results_tuple = ValType::Record(spec.results.to_vec());

    let host_callee = matches!(
        spec.callee,
        CalleeAbi::Host { .. } | CalleeAbi::HostAsync { .. }
    );
    let host_async = matches!(spec.callee, CalleeAbi::HostAsync { .. });
    if host_callee && spec.caller == CallerAbi::Memory {
        return Err(Error::InvalidComponent(
            "host-to-host calls need no adapter".into(),
        ));
    }
    // A host callee always needs host memory and the host allocator (for the
    // args and results tuples), plus its post-return to free them.
    let params_ptrs =
        host_callee || callee_sig.params_indirect || spec.params.iter().any(has_pointers);
    let results_ptrs = spec.results.iter().any(has_pointers);
    let memory_abi = spec.caller == CallerAbi::Memory;
    // Memory 0 (caller) is needed whenever memory 1 (callee) is, so the
    // indices stay fixed.
    let callee_memory = host_callee || params_ptrs || results_ptrs || callee_sig.results_indirect;
    let caller_memory = memory_abi || callee_memory;

    // Work out the imports and their function indices.
    let mut imports = Vec::new();
    if caller_memory {
        imports.push(AdapterImport::CallerMemory);
    }
    if callee_memory {
        imports.push(AdapterImport::CalleeMemory);
    }
    let mut func_imports = vec![AdapterImport::CalleeFunc];
    if params_ptrs {
        func_imports.push(AdapterImport::CalleeRealloc);
    }
    if results_ptrs {
        func_imports.push(AdapterImport::CallerRealloc);
    }
    if spec.callee_post_return || host_callee {
        func_imports.push(AdapterImport::CalleePostReturn);
    }
    let any_own = spec
        .params
        .iter()
        .chain(spec.results)
        .any(|t| has_kind(t, true));
    let any_borrow = spec.params.iter().any(|t| has_kind(t, false));
    if any_own {
        func_imports.push(AdapterImport::ResourceTransfer);
    }
    if any_borrow {
        func_imports.extend([
            AdapterImport::ResourceBorrow,
            AdapterImport::CallEnter,
            AdapterImport::CallExit,
        ]);
    }
    if host_async {
        func_imports.push(AdapterImport::Reenter);
    }
    let fidx = |k: AdapterImport| func_imports.iter().position(|&x| x == k).unwrap() as u32;
    imports.extend(&func_imports);

    let (adapter_params, adapter_results) = match spec.caller {
        CallerAbi::Flat => (lower_sig.params.clone(), lower_sig.results.clone()),
        CallerAbi::Memory => (vec![CoreType::I32, CoreType::I32], vec![]),
    };

    // Types, deduplicated.
    let mut types = TypeSection::new();
    let mut type_ids: HashMap<(Vec<CoreType>, Vec<CoreType>), u32> = HashMap::new();
    let mut ty = |p: Vec<CoreType>, r: Vec<CoreType>| {
        let n = type_ids.len() as u32;
        *type_ids.entry((p.clone(), r.clone())).or_insert_with(|| {
            types
                .ty()
                .function(p.into_iter().map(wt), r.into_iter().map(wt));
            n
        })
    };
    let realloc_ty = vec![CoreType::I32; 4];
    let mut import_sec = ImportSection::new();
    for &imp in &imports {
        let entity = match imp {
            AdapterImport::CallerMemory | AdapterImport::CalleeMemory => {
                EntityType::Memory(MemoryType {
                    minimum: 0,
                    maximum: None,
                    memory64: false,
                    shared: false,
                    page_size_log2: None,
                })
            }
            AdapterImport::CalleeFunc if host_async => {
                EntityType::Function(ty(vec![CoreType::I32; 3], vec![CoreType::I32]))
            }
            AdapterImport::CalleeFunc if host_callee => {
                EntityType::Function(ty(vec![CoreType::I32; 3], vec![CoreType::I32]))
            }
            AdapterImport::CalleeFunc => {
                EntityType::Function(ty(callee_sig.params.clone(), callee_sig.results.clone()))
            }
            AdapterImport::CalleeRealloc | AdapterImport::CallerRealloc => {
                EntityType::Function(ty(realloc_ty.clone(), vec![CoreType::I32]))
            }
            AdapterImport::CalleePostReturn if host_callee => {
                EntityType::Function(ty(vec![CoreType::I32], vec![]))
            }
            AdapterImport::CalleePostReturn => {
                EntityType::Function(ty(callee_sig.results.clone(), vec![]))
            }
            AdapterImport::ResourceTransfer | AdapterImport::ResourceBorrow => {
                EntityType::Function(ty(vec![CoreType::I32; 4], vec![CoreType::I32]))
            }
            AdapterImport::Reenter => {
                EntityType::Function(ty(vec![CoreType::I32], vec![CoreType::I32]))
            }
            AdapterImport::CallEnter | AdapterImport::CallExit => {
                EntityType::Function(ty(vec![], vec![]))
            }
        };
        import_sec.import(imp.module(), imp.field(), entity);
    }
    let adapter_ty = ty(adapter_params.clone(), adapter_results.clone());

    // Body.
    let opt_idx = |k: AdapterImport| {
        func_imports
            .iter()
            .position(|&x| x == k)
            .map_or(u32::MAX, |p| p as u32)
    };
    let mut g = Gen {
        ins: Vec::new(),
        nparams: adapter_params.len() as u32,
        locals: Vec::new(),
        resource_types: spec.resource_types.to_vec(),
        transfer: opt_idx(AdapterImport::ResourceTransfer),
        borrow: opt_idx(AdapterImport::ResourceBorrow),
    };
    if any_borrow {
        g.e(I::Call(fidx(AdapterImport::CallEnter)));
    }
    let to_callee = Dir {
        src_mem: CALLER_MEM,
        dst_mem: CALLEE_MEM,
        realloc: if params_ptrs {
            fidx(AdapterImport::CalleeRealloc)
        } else {
            u32::MAX
        },
        src_enc: spec.caller_encoding,
        dst_enc: spec.callee_encoding,
        src_table: spec.caller_table,
        dst_table: spec.callee_table,
    };
    let to_caller = Dir {
        src_mem: CALLEE_MEM,
        dst_mem: CALLER_MEM,
        realloc: if results_ptrs {
            fidx(AdapterImport::CallerRealloc)
        } else {
            u32::MAX
        },
        src_enc: spec.callee_encoding,
        dst_enc: spec.caller_encoding,
        src_table: spec.callee_table,
        dst_table: spec.caller_table,
    };

    if let CalleeAbi::Host { func_id } | CalleeAbi::HostAsync { func_id } = spec.callee {
        host_callee_body(
            &mut g,
            spec,
            &lower_sig,
            &params_tuple,
            &results_tuple,
            to_callee,
            to_caller,
            func_id,
            fidx(AdapterImport::CalleeFunc),
            fidx(AdapterImport::CalleePostReturn),
            host_async.then(|| fidx(AdapterImport::Reenter)),
        )?;
    } else {
        // 1. Parameters.
        if callee_sig.params_indirect {
            // Both sides spill to memory. The caller's tuple is at param 0 (flat
            // ABI) or args_ptr (memory ABI); either way it's local 0.
            let src = 0;
            let new = g.local(CoreType::I32);
            g.e(I::I32Const(0));
            g.e(I::I32Const(0));
            g.e(I::I32Const(params_tuple.alignment() as i32));
            g.e(I::I32Const(params_tuple.size() as i32));
            g.e(I::Call(to_callee.realloc));
            g.e(I::LocalSet(new));
            g.e(I::LocalGet(new));
            g.e(I::LocalGet(src));
            g.e(I::I32Const(params_tuple.size() as i32));
            g.e(I::MemoryCopy {
                dst_mem: CALLEE_MEM,
                src_mem: CALLER_MEM,
            });
            g.fixup_mem(to_callee, &params_tuple, new, 0)?;
            g.e(I::LocalGet(new));
        } else {
            let slots: Vec<Slot> = match spec.caller {
                CallerAbi::Flat => callee_sig
                    .params
                    .iter()
                    .enumerate()
                    .map(|(i, &t)| Slot {
                        local: i as u32,
                        ty: t,
                    })
                    .collect(),
                CallerAbi::Memory => g.load_flat(CALLER_MEM, &params_tuple, 0, 0)?,
            };
            g.rewrite_flat(to_callee, &params_tuple, &slots)?;
            for s in &slots {
                g.e(I::LocalGet(s.local));
            }
        }

        // 2. The call.
        g.e(I::Call(fidx(AdapterImport::CalleeFunc)));

        // 3. Results.
        if callee_sig.results_indirect {
            let ret = g.local(CoreType::I32);
            g.e(I::LocalSet(ret));
            // Destination: the caller's retptr (last lowered param) or results_ptr.
            let dst = match spec.caller {
                CallerAbi::Flat => lower_sig.params.len() as u32 - 1,
                CallerAbi::Memory => 1,
            };
            let size = results_tuple.size();
            if size > 0 {
                g.e(I::LocalGet(dst));
                g.e(I::LocalGet(ret));
                g.e(I::I32Const(size as i32));
                g.e(I::MemoryCopy {
                    dst_mem: CALLER_MEM,
                    src_mem: CALLEE_MEM,
                });
                g.fixup_mem(to_caller, &results_tuple, dst, 0)?;
            }
            if spec.callee_post_return {
                g.e(I::LocalGet(ret));
                g.e(I::Call(fidx(AdapterImport::CalleePostReturn)));
            }
        } else {
            let rs: Vec<Slot> = callee_sig
                .results
                .iter()
                .map(|&t| Slot {
                    local: g.local(t),
                    ty: t,
                })
                .collect();
            for s in rs.iter().rev() {
                g.e(I::LocalSet(s.local));
            }
            if spec.callee_post_return {
                for s in &rs {
                    g.e(I::LocalGet(s.local));
                }
                g.e(I::Call(fidx(AdapterImport::CalleePostReturn)));
            }
            // After post-return, which must see the callee's original values:
            // move any `own` handle in the result into the caller's table.
            g.rewrite_flat(to_caller, &results_tuple, &rs)?;
            match spec.caller {
                CallerAbi::Flat => {
                    for s in &rs {
                        g.e(I::LocalGet(s.local));
                    }
                }
                CallerAbi::Memory => g.store_flat(CALLER_MEM, &results_tuple, &rs, 1, 0)?,
            }
        }
    }
    if any_borrow {
        g.e(I::Call(fidx(AdapterImport::CallExit)));
    }
    g.e(I::End);

    // Assemble.
    let mut module = Module::new();
    module.section(&types);
    module.section(&import_sec);
    let mut funcs = FunctionSection::new();
    funcs.function(adapter_ty);
    module.section(&funcs);
    let mut exports = ExportSection::new();
    exports.export(ADAPTER_EXPORT, ExportKind::Func, func_imports.len() as u32);
    module.section(&exports);
    let mut f = Function::new(g.locals.iter().map(|&t| (1, wt(t))));
    for i in &g.ins {
        f.instruction(i);
    }
    let mut code = CodeSection::new();
    code.function(&f);
    module.section(&code);

    Ok(AdapterModule {
        wasm: module.finish(),
        imports,
        params: adapter_params,
        results: adapter_results,
    })
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "adapt_tests.rs"]
mod tests;

/// Guest (flat ABI) → Rust host function (memory ABI): write the args tuple
/// into host memory, call the dispatcher, then copy the results back.
#[allow(clippy::too_many_arguments)]
fn host_callee_body(
    g: &mut Gen,
    spec: &AdapterSpec,
    lower_sig: &crate::shared::abi::FlatSignature,
    params_tuple: &ValType,
    results_tuple: &ValType,
    to_host: Dir,
    to_guest: Dir,
    func_id: u32,
    dispatch: u32,
    post_return: u32,
    reenter: Option<u32>,
) -> Result<()> {
    debug_assert_eq!(spec.caller, CallerAbi::Flat);
    // Args tuple in host memory.
    let args = g.alloc_const(
        to_host.realloc,
        params_tuple.alignment(),
        params_tuple.size(),
    );
    if lower_sig.params_indirect {
        g.e(I::LocalGet(args));
        g.e(I::LocalGet(0));
        g.e(I::I32Const(params_tuple.size() as i32));
        g.e(I::MemoryCopy {
            dst_mem: CALLEE_MEM,
            src_mem: CALLER_MEM,
        });
        g.fixup_mem(to_host, params_tuple, args, 0)?;
    } else {
        let n = params_tuple.flatten().len();
        let slots: Vec<Slot> = lower_sig.params[..n]
            .iter()
            .enumerate()
            .map(|(i, &t)| Slot {
                local: i as u32,
                ty: t,
            })
            .collect();
        g.rewrite_flat(to_host, params_tuple, &slots)?;
        g.store_flat(CALLEE_MEM, params_tuple, &slots, args, 0)?;
    }
    let results = g.alloc_const(
        to_host.realloc,
        results_tuple.alignment(),
        results_tuple.size(),
    );

    g.e(I::I32Const(func_id as i32));
    g.e(I::LocalGet(args));
    g.e(I::LocalGet(results));
    g.e(I::Call(dispatch));
    if let Some(reenter) = reenter {
        // The suspending dispatcher returned a token for this call's store.
        g.e(I::Call(reenter));
    }
    // A failed host function: trap before touching its (unwritten) results.
    g.e(I::If(wasm_encoder::BlockType::Empty));
    g.e(I::Unreachable);
    g.e(I::End);

    if lower_sig.results_indirect {
        let retptr = lower_sig.params.len() as u32 - 1;
        let size = results_tuple.size();
        if size > 0 {
            g.e(I::LocalGet(retptr));
            g.e(I::LocalGet(results));
            g.e(I::I32Const(size as i32));
            g.e(I::MemoryCopy {
                dst_mem: CALLER_MEM,
                src_mem: CALLEE_MEM,
            });
            g.fixup_mem(to_guest, results_tuple, retptr, 0)?;
        }
        g.e(I::I32Const(func_id as i32));
        g.e(I::Call(post_return));
    } else {
        let vals = g.load_flat(CALLEE_MEM, results_tuple, results, 0)?;
        g.rewrite_flat(to_guest, results_tuple, &vals)?;
        g.e(I::I32Const(func_id as i32));
        g.e(I::Call(post_return));
        for v in vals {
            g.e(I::LocalGet(v.local));
        }
    }
    Ok(())
}
