# beichen-inventorywatch

Independent Rust/WASM inventory inspection plugin for BeichenMC with InvSee++-compatible commands/config/layout.

Target runtime: **BeichenMC `v0.2.0-mc26.3`** (`beichenmc:plugin` WIT / `wasm32-wasip2`).

## Build

```bash
rustup target add wasm32-wasip2
cargo build --release -p inventorywatch --target wasm32-wasip2
```

Output component: `target/wasm32-wasip2/release/inventorywatch.wasm`

### Host unit tests (`inventorywatch-core`)

```bash
cargo test --target x86_64-unknown-linux-gnu -p inventorywatch-core
```

## Interoperability Notice

This is an independent Rust implementation built for BeichenMC. No upstream source code is copied or bundled. Not affiliated with or endorsed by InvSee++ or its authors.

## License

MIT License (see `LICENSE`).
