# CLAUDE.md: gas-killer/gas-analyzer

Analysis library (EVMSketch), BD indexer, CLI and WASM estimator. Maintainers with access to the private `gas-killer/roadmap` repo should read its `CLAUDE.md`
first for project-wide context. The system doc is `docs/ARCHITECTURE.md`. Unbounded
simulation is in `docs/UNBOUNDED_MODE.md`.

## Layout

- Analysis library: `crates/core` (trace parsing, state-update extraction, `sim_profile.rs`), `crates/gas-estimator`,
  `crates/rpc`, `crates/evmsketch` (pinned-block replay; mainnet spec only), `crates/anvil` (legacy).
- Indexer service: `crates/indexer-*` (api, resolver, rpc, service, store, web).
- `crates/cli` (dev tool) and `crates/wasm` (published as `@gas-killer/analyzer-wasm`, used by the site).

## Commands

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test
cargo test -- --ignored --skip tracer_equivalence                 # needs RPC / anvil
cargo test -p gas-analyzer-evmsketch tracer_equivalence -- --ignored
cargo test -p gas-analyzer-core --features sp1-cc
wasm-pack test --node crates/wasm
make bench-save-baseline                                          # CI compares benches against the base branch
```

Benchmark fixtures are in Git LFS (`crates/evmsketch/benches/fixtures/`).

## Rules

- **This crate is a consensus input.** `service` nodes sign digests computed from this code. Any change to
  state-update encoding, tracing, or the `SimProfile` constants changes the digest. Say so in the PR, because
  the fleet has to switch at once.
- **Pins chain together:** reth (git tag), revm, alloy, `alloy-hardforks`, and `gas-killer/sp1-contract-call`
  (git rev) have to move together. Hard-fork support lands bottom-up. Internal notes:
  `gas-killer/roadmap`, `ethereum-upgrades/README.md`.
- `crates/core/src/sim_profile.rs` gas constants are pre-Amsterdam (known issue: Amsterdam reprices storage).
- The WASM estimator runs on empty state, so don't present its numbers as exact savings.

## Open work touching this repo

Glamsterdam bump (#292, held until mainnet's fork date), slashing MVP (#289, deliberately
unmerged), the unbounded and gkvm stack (#168 → #172 → `Rubydusa/gkvm-m6-host` → #198) and spec #75.
Slashing, unbounded and gkvm are postponed. Internal notes: `gas-killer/roadmap`, `prs/`.
