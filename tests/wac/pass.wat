
(component
  (import "my:math/ops@1.0.0" (instance $ops (export "double" (func (param "x" u32) (result u32)))))
  (import "ping" (func $ping (result u32)))
  (core module $m (func (export "own") (result i32) i32.const 5))
  (core instance $i (instantiate $m))
  (func $own (result u32) (canon lift (core func $i "own")))
  (export "own" (func $own))
  (export "my:math/ops@1.0.0" (instance $ops))
  (export "ping" (func $ping)))
