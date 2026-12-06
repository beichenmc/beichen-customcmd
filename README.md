# beichen-customcmd

Independent Rust/WASM custom command and chest-menu plugin for BeichenMC with MyCommand-compatible config and `/menu`.

Target runtime: **BeichenMC `v0.2.0-mc26.3`** (`beichenmc:plugin` WIT / `wasm32-wasip2`).

## Build

```bash
rustup target add wasm32-wasip2
cargo build --release --target wasm32-wasip2
```

Output component: `target/wasm32-wasip2/release/customcmd.wasm`

## Interoperability Notice

This is an independent Rust implementation built for BeichenMC. No upstream source code is copied or bundled. Not affiliated with or endorsed by MyCommand or its authors.

## License

MIT License (see `LICENSE`).
