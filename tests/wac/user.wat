
(component
  (import "my:math/ops@1.0.0" (instance $ops (export "double" (func (param "x" u32) (result u32)))))
  (import "ping" (func $ping (result u32)))
  (core func $double (canon lower (func $ops "double")))
  (core func $p (canon lower (func $ping)))
  (core module $m
    (import "x" "double" (func $double (param i32) (result i32)))
    (import "x" "ping" (func $ping (result i32)))
    (func (export "run") (param i32) (result i32)
      local.get 0 call $double call $ping i32.add))
  (core instance $i (instantiate $m
    (with "x" (instance (export "double" (func $double)) (export "ping" (func $p))))))
  (func (export "run") (param "x" u32) (result u32) (canon lift (core func $i "run"))))
