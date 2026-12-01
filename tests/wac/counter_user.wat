
(component
  (import "counter" (type $c (sub resource)))
  (import "make" (func $make-c (param "start" u32) (result (own $c))))
  (import "get" (func $get-c (param "c" (borrow $c)) (result u32)))
  (core func $make (canon lower (func $make-c)))
  (core func $get (canon lower (func $get-c)))
  (core func $drop (canon resource.drop $c))
  (core module $m
    (import "i" "make" (func $make (param i32) (result i32)))
    (import "i" "get" (func $get (param i32) (result i32)))
    (import "i" "drop" (func $drop (param i32)))
    ;; run(start) = get(h) + get(h), then drop(h)
    (func (export "run") (param $s i32) (result i32) (local $h i32) (local $v i32)
      local.get $s call $make local.set $h
      local.get $h call $get local.get $h call $get i32.add local.set $v
      local.get $h call $drop
      local.get $v)
    ;; keep(start) -> own<counter>: hand a new counter to the caller
    (func (export "keep") (param i32) (result i32) local.get 0 call $make))
  (core instance $i (instantiate $m (with "i" (instance
    (export "make" (func $make)) (export "get" (func $get)) (export "drop" (func $drop))))))
  (func (export "run") (param "start" u32) (result u32) (canon lift (core func $i "run")))
)
