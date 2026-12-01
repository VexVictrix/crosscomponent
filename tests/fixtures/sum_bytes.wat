;; Spike callee: a hand-written core module shaped like a lowered component
;; export `sum-bytes: func(s: string) -> u32`. It has its own memory, a bump
;; `realloc`, and imports one host function (guest -> host call path).
(module
  (import "host" "observe" (func $observe (param i32)))
  (memory (export "memory") 17)
  (global $bump (mut i32) (i32.const 1024))

  (func (export "realloc") (param i32 i32 i32 i32) (result i32)
    (local $p i32)
    ;; p = align_up(bump, align); bump = p + new_size
    global.get $bump local.get 2 i32.add i32.const 1 i32.sub
    i32.const 0 local.get 2 i32.sub i32.and
    local.set $p
    local.get $p local.get 3 i32.add global.set $bump
    local.get $p)

  (func (export "sum_bytes") (param $ptr i32) (param $len i32) (result i32)
    (local $i i32) (local $acc i32)
    block
      loop
        local.get $i local.get $len i32.ge_u br_if 1
        local.get $acc
        local.get $ptr local.get $i i32.add i32.load8_u
        i32.add local.set $acc
        local.get $i i32.const 1 i32.add local.set $i
        br 0
      end
    end
    local.get $len call $observe
    ;; spike only: free everything after each call
    i32.const 1024 global.set $bump
    local.get $acc)

  ;; Benchmark callee: does no work, so the adapter's copy cost is measured
  ;; alone. Returns len (equal to the byte sum when every byte is 1).
  (func (export "copy_only") (param i32) (param $len i32) (result i32)
    i32.const 1024 global.set $bump
    local.get $len))
