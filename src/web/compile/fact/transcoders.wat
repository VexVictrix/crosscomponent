;; String transcoders for wasmtime's fused adapters (calls between nested
;; components), which import them as host functions. Here they're plain
;; wasm over the two memories, instantiated once per (from, to) pair.
;; Semantics follow wasmtime's libcalls; invalid input traps.
(module
  (import "t" "from" (memory $from 0))
  (import "t" "to" (memory $to 0))

  ;; (src, len, dst): copy `len` code units of 1 or 2 bytes.
  (func (export "copy8") (param $s i32) (param $n i32) (param $d i32)
    local.get $d local.get $s local.get $n memory.copy $to $from)
  (func (export "copy16") (param $s i32) (param $n i32) (param $d i32)
    local.get $d local.get $s local.get $n i32.const 1 i32.shl memory.copy $to $from)

  ;; A continuation byte at `p` (< end), as its low 6 bits; traps otherwise.
  (func $cont (param $p i32) (param $end i32) (result i32) (local $b i32)
    local.get $p local.get $end i32.ge_u
    if unreachable end
    local.get $p i32.load8_u $from local.tee $b
    i32.const 0xC0 i32.and i32.const 0x80 i32.ne
    if unreachable end
    local.get $b i32.const 0x3F i32.and)

  ;; (src, len, dst) -> units written. `dst` has room for `len` units.
  (func (export "utf8-to-utf16") (param $s i32) (param $n i32) (param $d i32) (result i32)
    (local $end i32) (local $o i32) (local $b i32) (local $c i32)
    local.get $s local.get $n i32.add local.set $end
    local.get $d local.set $o
    block $done
      loop $next
        local.get $s local.get $end i32.ge_u br_if $done
        local.get $s i32.load8_u $from local.set $b
        block $decoded
          ;; 1 byte
          local.get $b i32.const 0x80 i32.lt_u
          if
            local.get $b local.set $c
            local.get $s i32.const 1 i32.add local.set $s
            br $decoded
          end
          ;; 2 bytes: C2..DF
          local.get $b i32.const 0xE0 i32.lt_u
          if
            local.get $b i32.const 0xC2 i32.lt_u if unreachable end
            local.get $b i32.const 0x1F i32.and i32.const 6 i32.shl
            local.get $s i32.const 1 i32.add local.get $end call $cont
            i32.or local.set $c
            local.get $s i32.const 2 i32.add local.set $s
            br $decoded
          end
          ;; 3 bytes: E0..EF, no overlongs or surrogates
          local.get $b i32.const 0xF0 i32.lt_u
          if
            local.get $b i32.const 0x0F i32.and i32.const 12 i32.shl
            local.get $s i32.const 1 i32.add local.get $end call $cont i32.const 6 i32.shl
            i32.or
            local.get $s i32.const 2 i32.add local.get $end call $cont
            i32.or local.tee $c
            i32.const 0x800 i32.lt_u if unreachable end
            local.get $c i32.const 0xF800 i32.and i32.const 0xD800 i32.eq if unreachable end
            local.get $s i32.const 3 i32.add local.set $s
            br $decoded
          end
          ;; 4 bytes: F0..F4, 0x10000..0x10FFFF
          local.get $b i32.const 0xF5 i32.ge_u if unreachable end
          local.get $b i32.const 0x07 i32.and i32.const 18 i32.shl
          local.get $s i32.const 1 i32.add local.get $end call $cont i32.const 12 i32.shl
          i32.or
          local.get $s i32.const 2 i32.add local.get $end call $cont i32.const 6 i32.shl
          i32.or
          local.get $s i32.const 3 i32.add local.get $end call $cont
          i32.or local.tee $c
          i32.const 0x10000 i32.lt_u if unreachable end
          local.get $c i32.const 0x10FFFF i32.gt_u if unreachable end
          local.get $s i32.const 4 i32.add local.set $s
        end
        ;; Write `c` as UTF-16.
        local.get $c i32.const 0x10000 i32.lt_u
        if
          local.get $o local.get $c i32.store16 $to
          local.get $o i32.const 2 i32.add local.set $o
        else
          local.get $c i32.const 0x10000 i32.sub local.set $c
          local.get $o
          local.get $c i32.const 10 i32.shr_u i32.const 0xD800 i32.or
          i32.store16 $to
          local.get $o
          local.get $c i32.const 0x3FF i32.and i32.const 0xDC00 i32.or
          i32.store16 $to offset=2
          local.get $o i32.const 4 i32.add local.set $o
        end
        br $next
      end
    end
    local.get $o local.get $d i32.sub i32.const 1 i32.shr_u)

  ;; (src, src_len, dst, dst_len, first_pass) -> (units read, bytes written).
  ;; Stops early when the next character doesn't fit, or (first pass) at
  ;; the first non-ASCII character; the adapter calls again with more room.
  (func (export "utf16-to-utf8")
    (param $s i32) (param $n i32) (param $d i32) (param $dn i32) (param $first i32)
    (result i32 i32)
    (local $i i32) (local $w i32) (local $u i32) (local $u2 i32) (local $c i32)
    (local $units i32) (local $len i32) (local $o i32)
    block $done
      loop $next
        local.get $i local.get $n i32.ge_u br_if $done
        local.get $s local.get $i i32.const 1 i32.shl i32.add i32.load16_u $from local.set $u
        i32.const 1 local.set $units
        local.get $u local.set $c
        local.get $u i32.const 0xF800 i32.and i32.const 0xD800 i32.eq
        if
          ;; a lone low surrogate, or a high one without its pair, is invalid
          local.get $u i32.const 0xDC00 i32.ge_u if unreachable end
          local.get $i i32.const 1 i32.add local.get $n i32.ge_u if unreachable end
          local.get $s local.get $i i32.const 1 i32.add i32.const 1 i32.shl i32.add
          i32.load16_u $from local.tee $u2
          i32.const 0xFC00 i32.and i32.const 0xDC00 i32.ne if unreachable end
          local.get $u i32.const 0xD800 i32.sub i32.const 10 i32.shl
          local.get $u2 i32.const 0xDC00 i32.sub i32.or
          i32.const 0x10000 i32.add local.set $c
          i32.const 2 local.set $units
        end
        local.get $first if
          local.get $c i32.const 0x80 i32.ge_u br_if $done
        end
        local.get $c i32.const 0x80 i32.lt_u
        if (result i32) i32.const 1
        else
          local.get $c i32.const 0x800 i32.lt_u
          if (result i32) i32.const 2
          else
            local.get $c i32.const 0x10000 i32.lt_u
            if (result i32) i32.const 3 else i32.const 4 end
          end
        end
        local.set $len
        local.get $dn local.get $w i32.sub local.get $len i32.lt_u br_if $done
        local.get $d local.get $w i32.add local.set $o
        block $written
          local.get $len i32.const 1 i32.eq if
            local.get $o local.get $c i32.store8 $to
            br $written
          end
          local.get $len i32.const 2 i32.eq if
            local.get $o local.get $c i32.const 6 i32.shr_u i32.const 0xC0 i32.or i32.store8 $to
            local.get $o local.get $c i32.const 0x3F i32.and i32.const 0x80 i32.or i32.store8 $to offset=1
            br $written
          end
          local.get $len i32.const 3 i32.eq if
            local.get $o local.get $c i32.const 12 i32.shr_u i32.const 0xE0 i32.or i32.store8 $to
            local.get $o local.get $c i32.const 6 i32.shr_u i32.const 0x3F i32.and i32.const 0x80 i32.or
            i32.store8 $to offset=1
            local.get $o local.get $c i32.const 0x3F i32.and i32.const 0x80 i32.or i32.store8 $to offset=2
            br $written
          end
          local.get $o local.get $c i32.const 18 i32.shr_u i32.const 0xF0 i32.or i32.store8 $to
          local.get $o local.get $c i32.const 12 i32.shr_u i32.const 0x3F i32.and i32.const 0x80 i32.or
          i32.store8 $to offset=1
          local.get $o local.get $c i32.const 6 i32.shr_u i32.const 0x3F i32.and i32.const 0x80 i32.or
          i32.store8 $to offset=2
          local.get $o local.get $c i32.const 0x3F i32.and i32.const 0x80 i32.or i32.store8 $to offset=3
        end
        local.get $w local.get $len i32.add local.set $w
        local.get $i local.get $units i32.add local.set $i
        br $next
      end
    end
    local.get $i local.get $w))
