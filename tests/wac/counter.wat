
(component
  (core module $impl
    (global $drops (mut i32) (i32.const 0))
    (func (export "dtor") (param i32)
      global.get $drops i32.const 1 i32.add global.set $drops)
    (func (export "get") (param i32) (result i32) local.get 0 i32.const 1000 i32.add)
    (func (export "drops") (result i32) global.get $drops))
  (core instance $impl (instantiate $impl))
  (alias core export $impl "dtor" (core func $dtor))
  (type $counter (resource (rep i32) (dtor (core func $dtor))))
  (core func $new (canon resource.new $counter))
  (core module $glue
    (import "rt" "new" (func $new (param i32) (result i32)))
    (func (export "make") (param i32) (result i32) local.get 0 call $new))
  (core instance $glue (instantiate $glue (with "rt" (instance (export "new" (func $new))))))
  (export $c "counter" (type $counter))
  (func (export "make") (param "start" u32) (result (own $c))
    (canon lift (core func $glue "make")))
  (func (export "get") (param "c" (borrow $c)) (result u32)
    (canon lift (core func $impl "get")))
  (func (export "drops") (result u32)
    (canon lift (core func $impl "drops"))))
