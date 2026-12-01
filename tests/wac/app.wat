
(component
  (import "my:greeter/api@1.2.3" (instance $greeter
    (export "greet" (func (param "name" string) (result string)))
    (export "add" (func (param "a" u32) (param "b" u32) (result u32)))))
  (import "my:host/log@1.0.0" (instance $log
    (export "write" (func (param "msg" string) (result u32)))))

  (core module $libc 
  (memory (export "memory") 1)
  (global $bump (mut i32) (i32.const 1024))
  (func $realloc (export "realloc") (param i32 i32 i32 i32) (result i32)
    (local $p i32)
    global.get $bump local.get 2 i32.add i32.const 1 i32.sub
    i32.const 0 local.get 2 i32.sub i32.and local.set $p
    local.get $p local.get 3 i32.add global.set $bump
    global.get $bump memory.size i32.const 16 i32.shl i32.gt_u
    if
      global.get $bump memory.size i32.const 16 i32.shl i32.sub
      i32.const 65535 i32.add i32.const 16 i32.shr_u memory.grow drop
    end
    local.get 0
    if
      local.get $p local.get 0
      local.get 1 local.get 3 local.get 1 local.get 3 i32.lt_u select
      memory.copy
    end
    local.get $p)
  (func (export "reset") (param i32) i32.const 1024 global.set $bump)
)
  (core instance $libc (instantiate $libc))
  (alias core export $libc "memory" (core memory $mem))
  (alias core export $libc "realloc" (core func $realloc))

  (core func $greet (canon lower (func $greeter "greet") (memory $mem) (realloc $realloc)))
  (core func $add (canon lower (func $greeter "add")))
  (core func $write (canon lower (func $log "write") (memory $mem) (realloc $realloc)))

  (core module $main
    (import "libc" "memory" (memory 1))
    (import "imports" "greet" (func $greet (param i32 i32 i32)))
    (import "imports" "add" (func $add (param i32 i32) (result i32)))
    (import "imports" "write" (func $write (param i32 i32) (result i32)))
    ;; run(name) -> string: greet(name), log it, return the greeting.
    (func (export "run") (param $p i32) (param $n i32) (result i32)
      local.get $p local.get $n i32.const 16 call $greet
      i32.const 16 i32.load i32.const 20 i32.load call $write drop
      i32.const 16)
    ;; sum3(a, b, c) = add(add(a, b), c): scalar import, linked directly.
    (func (export "sum3") (param i32 i32 i32) (result i32)
      local.get 0 local.get 1 call $add local.get 2 call $add)
    ;; loop-greet(name, n) -> u32: call greet n times (benchmark).
    (func (export "loop-greet") (param $p i32) (param $n i32) (param $k i32) (result i32)
      (local $i i32)
      block loop
        local.get $i local.get $k i32.ge_u br_if 1
        local.get $p local.get $n i32.const 16 call $greet
        local.get $i i32.const 1 i32.add local.set $i
        br 0
      end end
      local.get $k)
    ;; loop-add(k) -> u32: call add k times (benchmark).
    (func (export "loop-add") (param $k i32) (result i32)
      (local $i i32) (local $a i32)
      block loop
        local.get $i local.get $k i32.ge_u br_if 1
        local.get $a local.get $i call $add local.set $a
        local.get $i i32.const 1 i32.add local.set $i
        br 0
      end end
      local.get $a))
  (core instance $main (instantiate $main
    (with "libc" (instance $libc))
    (with "imports" (instance
      (export "greet" (func $greet))
      (export "add" (func $add))
      (export "write" (func $write))))))

  (func (export "run") (param "name" string) (result string)
    (canon lift (core func $main "run") (memory $mem) (realloc $realloc)))
  (func (export "sum3") (param "a" u32) (param "b" u32) (param "c" u32) (result u32)
    (canon lift (core func $main "sum3")))
  (func (export "loop-greet") (param "name" string) (param "k" u32) (result u32)
    (canon lift (core func $main "loop-greet") (memory $mem) (realloc $realloc)))
  (func (export "loop-add") (param "k" u32) (result u32)
    (canon lift (core func $main "loop-add"))))
