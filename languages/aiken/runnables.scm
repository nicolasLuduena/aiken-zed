(
  (test
    "test"
    (identifier) @run @aiken_test)
  (#set! tag aiken-test)
)

(
  (benchmark
    "bench"
    (identifier) @run @aiken_bench)
  (#set! tag aiken-bench)
)
