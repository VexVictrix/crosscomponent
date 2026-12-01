
(component
  (core module $m 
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

    (func (export "greet") (param $p i32) (param $n i32) (result i32)
      (local $d i32) (local $ret i32)
      ;; d = realloc(2 * (n + 4)); "Hi, " as UTF-16 then the name's units
      i32.const 0 i32.const 0 i32.const 2
      local.get $n i32.const 4 i32.add i32.const 1 i32.shl
      call $realloc local.set $d
      local.get $d i32.const 0x48 i32.store16
      local.get $d i32.const 0x69 i32.store16 offset=2
      local.get $d i32.const 0x2C i32.store16 offset=4
      local.get $d i32.const 0x20 i32.store16 offset=6
      local.get $d i32.const 8 i32.add local.get $p local.get $n i32.const 1 i32.shl memory.copy
      i32.const 0 i32.const 0 i32.const 4 i32.const 8 call $realloc local.set $ret
      local.get $ret local.get $d i32.store
      local.get $ret local.get $n i32.const 4 i32.add i32.store offset=4
      local.get $ret)
    (func (export "add") (param i32 i32) (result i32) local.get 0 local.get 1 i32.add))
  (core instance $i (instantiate $m))
  (alias core export $i "memory" (core memory $mem))
  (alias core export $i "realloc" (core func $realloc))
  (alias core export $i "reset" (core func $reset))
  (func $greet (param "name" string) (result string)
    (canon lift (core func $i "greet") (memory $mem) (realloc $realloc) (post-return $reset)
      string-encoding=utf16))
  (func $add (param "a" u32) (param "b" u32) (result u32)
    (canon lift (core func $i "add")))
  (instance $api (export "greet" (func $greet)) (export "add" (func $add)))
  (export "my:greeter/api@1.2.3" (instance $api)))
