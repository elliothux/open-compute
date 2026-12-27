# Standalone raw `.wasm` Worker fixture

Zero-dependency Rust `#![no_std]` crate compiled directly to `wasm32-unknown-unknown` with an explicit 2 MiB linear memory ceiling (`--max-memory=2097152`) and loaded in a JS Worker as an official `application/wasm` `WebAssembly.Module`:

- `WebAssembly.Module` instantiation with host imports (`env.host_scale`, `env.host_record`) and exports (`add`, `scaled_sum`, `fnv1a_checksum`)
- Linear memory read/write and bounded `memory.grow` (`grow_pages`)
- Official KV, D1, R2 bindings and `WorkerEntrypoint` RPC (`wasmCompute`) callable from JS/Rust/Python
- Controlled Wasm trap (`unreachable`) and post-trap health recovery

Build locally:

```sh
cargo build --target wasm32-unknown-unknown --release --target-dir ../../.temp/i203-wasm-target
```
