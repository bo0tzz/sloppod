;; A wait's check (#72) for dev/e2e.sh that never ends, so every run times out.
(module
  (func (export "check") (result i32)
    (loop $forever (br $forever))
    (i32.const 0)))
