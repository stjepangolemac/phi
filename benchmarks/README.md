# Code-mode benchmark

Run from the repository root:

```sh
cargo run -p phi-runtime --example code_mode_benchmark
```

The benchmark compares one atomic file read and an eight-read fan-out through direct capability RPC versus the `compute` lifecycle interface. It reports estimated prompt/context tokens, completion, retries, latency, Deno-host startup, and resident memory. Token estimates include all three lifecycle tool schemas, use serialized bytes divided by four, and are comparative rather than tokenizer-exact.
