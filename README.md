# Inventory Profiles Next for NCLR

Port of [Inventory Profiles Next](https://github.com/blackd/Inventory-Profiles) to the Horizon mod API, built for the pinned 6-patch SDK (`69ab572` + patches 0001-0006).

- Mod id: `ipn`
- Version: `0.2.0`
- License: `AGPL-3.0-only` — the upstream license file is included verbatim in this repository.
- Credits: Original Inventory Profiles Next by blackd; ported to Horizon.

Sort your inventory and move stacks in bulk. A port of blackd's Inventory Profiles Next to the Horizon mod API.

## Build

Place this directory at `sdk-tree/mods/ipn/` in a Horizon SDK checkout, then:

```sh
cargo-horizon-mod build --wasm
```

The relative path dependency in `Cargo.toml` expects the SDK's `crates/horizon-mod-api`.
