;; Callee for adapter tests: core functions shaped like canonical-ABI lifts.
(module
  (memory (export "memory") 1)
  (global $bump (mut i32) (i32.const 4096))

  (func $realloc (export "realloc") (param i32 i32 i32 i32) (result i32)
    (local $p i32)
    global.get $bump local.get 2 i32.add i32.const 1 i32.sub
    i32.const 0 local.get 2 i32.sub i32.and local.set $p
    local.get $p local.get 3 i32.add global.set $bump
    ;; grow memory if the bump pointer passed the end
    global.get $bump memory.size i32.const 16 i32.shl i32.gt_u
    if
      global.get $bump memory.size i32.const 16 i32.shl i32.sub
      i32.const 65535 i32.add i32.const 16 i32.shr_u
      memory.grow drop
    end
    ;; real realloc semantics: keep min(old_size, new_size) bytes
    local.get 0
    if
      local.get $p local.get 0
      local.get 1 local.get 3 local.get 1 local.get 3 i32.lt_u select
      memory.copy
    end
    local.get $p)

  ;; post-return for indirect results: free everything
  (func (export "reset") (param i32)
    i32.const 4096 global.set $bump)

  (func $sum (param $p i32) (param $n i32) (result i32)
    (local $i i32) (local $a i32)
    block loop
      local.get $i local.get $n i32.ge_u br_if 1
      local.get $a local.get $p local.get $i i32.add i32.load8_u i32.add local.set $a
      local.get $i i32.const 1 i32.add local.set $i
      br 0
    end end
    local.get $a)

  ;; concat: func(a: string, b: string) -> string
  (func (export "concat") (param i32 i32 i32 i32) (result i32)
    (local $d i32) (local $ret i32)
    i32.const 0 i32.const 0 i32.const 1 local.get 1 local.get 3 i32.add call $realloc local.set $d
    local.get $d local.get 0 local.get 1 memory.copy
    local.get $d local.get 1 i32.add local.get 2 local.get 3 memory.copy
    i32.const 0 i32.const 0 i32.const 4 i32.const 8 call $realloc local.set $ret
    local.get $ret local.get $d i32.store
    local.get $ret local.get 1 local.get 3 i32.add i32.store offset=4
    local.get $ret)

  ;; list-sum: func(xs: list<string>) -> u32   (sum of all bytes)
  (func (export "list_sum") (param $p i32) (param $n i32) (result i32)
    (local $i i32) (local $a i32) (local $e i32)
    block loop
      local.get $i local.get $n i32.ge_u br_if 1
      local.get $p local.get $i i32.const 8 i32.mul i32.add local.set $e
      local.get $a local.get $e i32.load local.get $e i32.load offset=4 call $sum i32.add local.set $a
      local.get $i i32.const 1 i32.add local.set $i
      br 0
    end end
    local.get $a)

  ;; pick: func(o: option<string>, r: result<u64, string>) -> u32
  ;; flat: (o.disc, o.ptr, o.len, r.disc, r.payload: i64, r.len)
  (func (export "pick") (param i32 i32 i32 i32 i64 i32) (result i32)
    (local $a i32)
    local.get 0 if local.get 1 local.get 2 call $sum local.set $a end
    local.get 3
    if (result i32)
      local.get 4 i32.wrap_i64 local.get 5 call $sum
    else
      local.get 4 i32.wrap_i64
    end
    local.get $a i32.add)

  ;; many: func(17 x u32, s: string) -> u32   (params spill: one pointer)
  (func (export "many") (param $t i32) (result i32)
    (local $i i32) (local $a i32)
    block loop
      local.get $i i32.const 17 i32.ge_u br_if 1
      local.get $a local.get $t local.get $i i32.const 4 i32.mul i32.add i32.load i32.add local.set $a
      local.get $i i32.const 1 i32.add local.set $i
      br 0
    end end
    local.get $a local.get $t i32.load offset=68 local.get $t i32.load offset=72 call $sum i32.add)

  ;; make-list: func(n: u32) -> list<string>   element i = (i+1) x ('a'+i)
  (func (export "make_list") (param $n i32) (result i32)
    (local $arr i32) (local $i i32) (local $s i32) (local $ret i32) (local $e i32)
    i32.const 0 i32.const 0 i32.const 4 local.get $n i32.const 8 i32.mul call $realloc local.set $arr
    block loop
      local.get $i local.get $n i32.ge_u br_if 1
      i32.const 0 i32.const 0 i32.const 1 local.get $i i32.const 1 i32.add call $realloc local.set $s
      local.get $s i32.const 97 local.get $i i32.add local.get $i i32.const 1 i32.add memory.fill
      local.get $arr local.get $i i32.const 8 i32.mul i32.add local.set $e
      local.get $e local.get $s i32.store
      local.get $e local.get $i i32.const 1 i32.add i32.store offset=4
      local.get $i i32.const 1 i32.add local.set $i
      br 0
    end end
    i32.const 0 i32.const 0 i32.const 4 i32.const 8 call $realloc local.set $ret
    local.get $ret local.get $arr i32.store
    local.get $ret local.get $n i32.store offset=4
    local.get $ret)

  ;; add: func(a: u32, b: u32) -> u32   (scalar, for the memory ABI)
  (func (export "add") (param i32 i32) (result i32)
    local.get 0 local.get 1 i32.add)

  ;; echo: func(s: string) -> string. Copies `len << shift` bytes.
  (func $echo (param $p i32) (param $n i32) (param $shift i32) (result i32)
    (local $d i32) (local $ret i32) (local $bytes i32)
    local.get $n local.get $shift i32.shl local.set $bytes
    i32.const 0 i32.const 0 i32.const 2 local.get $bytes call $realloc local.set $d
    local.get $d local.get $p local.get $bytes memory.copy
    i32.const 0 i32.const 0 i32.const 4 i32.const 8 call $realloc local.set $ret
    local.get $ret local.get $d i32.store
    local.get $ret local.get $n i32.store offset=4
    local.get $ret)
  (func (export "echo8") (param i32 i32) (result i32)
    local.get 0 local.get 1 i32.const 0 call $echo)
  (func (export "echo16") (param i32 i32) (result i32)
    local.get 0 local.get 1 i32.const 1 call $echo)

  ;; units: func(xs: list<string>) -> u32  (sum of string lengths)
  (func (export "units") (param $p i32) (param $n i32) (result i32)
    (local $i i32) (local $a i32)
    block loop
      local.get $i local.get $n i32.ge_u br_if 1
      local.get $a local.get $p local.get $i i32.const 8 i32.mul i32.add i32.load offset=4 i32.add local.set $a
      local.get $i i32.const 1 i32.add local.set $i
      br 0
    end end
    local.get $a)

  ;; res3: func(a: own<r>, b: borrow<r>) -> own<r>  (returns a + b)
  (func (export "res3") (param i32 i32) (result i32)
    local.get 0 local.get 1 i32.add))
