# Code-mode benchmark

Run from the repository root:

```sh
cargo run -p phi-runtime --example code_mode_benchmark
```

The benchmark compares one atomic file read and an eight-read fan-out through direct capability RPC versus the single `execute` interface. It reports estimated prompt/context tokens, completion, retries, latency, Deno-host startup, and resident memory. Token estimates use serialized bytes divided by four; they are comparative, not tokenizer-exact.
