//! FACT: a fused adapter compiler for the browser.
//!
//! For each import→export edge we either link directly (no adapter at all) or
//! generate a core wasm adapter. The adapter imports both linear memories
//! (multi-memory) and moves arguments and results with `memory.copy`, so no
//! JS runs during a call. See `docs/DESIGN.md` §5.

pub mod adapt;
pub mod adapter;
pub mod copy;
pub mod shim;

use crate::shared::abi::{Direction, FlatSignature, ValType, flatten_func};

/// How a single import is satisfied by an export.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkStrategy {
    /// The importer's core import gets the exporter's core funcref directly.
    /// Scalars only, no post-return. This is the fastest path: no adapter.
    Direct,
    /// A generated adapter function sits between the two instances.
    Fused(FusedReason),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FusedReason {
    /// Strings, lists, or resources need copying or handle transfer.
    Memory,
    /// The flat signature spilled into memory (more than 16 params or more than 1 result).
    Indirect,
    /// The callee has a post-return function.
    PostReturn,
    /// Async calling conventions differ, or the callee is async.
    Async,
}

/// Facts about the callee export that affect strategy.
#[derive(Clone, Copy, Debug, Default)]
pub struct CalleeOptions {
    pub has_post_return: bool,
    pub is_async: bool,
}

pub fn choose_strategy(
    params: &[ValType],
    results: &[ValType],
    callee: CalleeOptions,
) -> LinkStrategy {
    if callee.is_async {
        return LinkStrategy::Fused(FusedReason::Async);
    }
    if params.iter().chain(results).any(ValType::needs_memory) {
        return LinkStrategy::Fused(FusedReason::Memory);
    }
    let FlatSignature {
        params_indirect,
        results_indirect,
        ..
    } = flatten_func(params, results, Direction::Lift);
    if params_indirect || results_indirect {
        return LinkStrategy::Fused(FusedReason::Indirect);
    }
    if callee.has_post_return {
        return LinkStrategy::Fused(FusedReason::PostReturn);
    }
    LinkStrategy::Direct
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scalars_link_directly() {
        let s = choose_strategy(
            &[ValType::U32, ValType::F64],
            &[ValType::S64],
            Default::default(),
        );
        assert_eq!(s, LinkStrategy::Direct);
    }

    #[test]
    fn strings_need_adapter() {
        let s = choose_strategy(&[ValType::String], &[], Default::default());
        assert_eq!(s, LinkStrategy::Fused(FusedReason::Memory));
    }

    #[test]
    fn multi_scalar_results_spill() {
        let s = choose_strategy(
            &[],
            &[ValType::Tuple(vec![ValType::U32; 2])],
            Default::default(),
        );
        assert_eq!(s, LinkStrategy::Fused(FusedReason::Indirect));
    }
}
