# Developing preload-ng

This document is for contributors (human or AI). It explains the repository
layout, runtime design, contracts, and how to work on the codebase.

## Repository layout

- `crates/cli` — binary entrypoint, CLI parsing, and the status socket server.
- `crates/config` — configuration types + TOML loading/merging.
- `crates/orchestrator` — core engine, model, prediction, planning, metrics, and
  persistence.
- `crates/tui` — terminal UI, shared by `--tui` and `top`.
- `crates/xtask` — benchmark and verification harness. **Not** in
  `default-members`: it drops the page cache and needs root, so a bare
  `cargo build` never selects it.
- `docs/` — ADRs, example config, and the original 2006 thesis PDF.

All crates are part of a Cargo workspace under `crates/`.

## Design overview (high level)

The system is organized around a small set of replaceable components that follow
clear contracts. The orchestrator owns all runtime state, and all behavior
flows through a single engine loop.

### Runtime pipeline

Each cycle follows this order:

1. **Scan**: collect a stream of observation events (processes + maps + memstat).
2. **Update**: update the model (exes, maps, markov edges, active set).
3. **Predict**: compute exe and map scores for the next cycle.
4. **Plan**: select maps to prefetch within a memory budget, skipping any the
   previous cycles found already cached.
5. **Prefetch**: execute the plan with the selected backend.

Each stage is timed separately and the results published in a
[`StatusSnapshot`](#observability) at the end of every tick.

The orchestrator exposes:

- `PreloadEngine::tick()` — run one full cycle, no sleeping.
- `PreloadEngine::run_until(cancel, control_rx)` — continuous loop with sleep
  pacing, autosave, and control events.

### Observability

`PreloadEngine` publishes a `StatusSnapshot` to a `tokio::sync::watch` channel
at the end of every tick. That snapshot is the single representation of engine
state; the TUI, the status socket, and the benchmarks all consume it, so there
is one definition to keep correct rather than three.

`watch` is the right shape: consumers only want the latest value, a slow
consumer cannot stall the engine, and sending with no subscribers costs
nothing, so ordinary operation pays no price for the mechanism existing.

`status::build_snapshot` is a free function over borrowed state, so what a
snapshot contains is unit-testable without constructing an engine.

`metrics::AccuracyTracker` correlates what was prefetched against what fanotify
subsequently saw opened. `ObservationEvent::MapSeen` is tagged with its origin
for this reason: `/proc/[pid]/maps` means "currently mapped", fanotify means
"just opened", and only the latter confirms a hit. Counting the former would
credit preload-ng for the maps of processes that were already running.

### Runtime control (signals)

Signals are handled in the CLI, converted to control events, and fed to the
engine loop:

- **SIGHUP** → reload config (rebuilds admission/updater/predictor/planner/prefetcher).
- **SIGUSR1** → dump current config and state summary.
- **SIGUSR2** → save state immediately.
- **Ctrl‑C** → graceful shutdown (save if configured).

## Core domain vocabulary

These names show up throughout the codebase:

- `ExeKey` — stable identifier for an executable (path).
- `MapSegment` — a mapped file region (path, offset, length, update_time).
- `MarkovEdge` — statistics for exe transitions and co‑running time.
- `ActiveSet` — recently‑seen executables used to bound Markov edges.
- `Stores` — in‑memory state container (exes, maps, exe→map index, markov graph).

Active‑set Markov edges are **lazy**: edges exist only among recently observed
exes, reducing O(N^2) growth. Missing edges are treated as neutral evidence in
prediction.

## Key contracts (traits)

All core behavior is behind small traits so components can be swapped in tests
or future features.

- `Scanner`: produces `ObservationEvent` streams. The default,
  `CompositeScanner`, holds a `Vec<Box<dyn ObservationSource>>` and frames
  their output.
  - `ObservationSource`: one way of observing. `ProcfsSource` walks `/proc`;
    `FanotifySource` drains the `FAN_OPEN` watcher; `PluginSource` supervises an
    external process (see `docs/plugin-protocol.md`). They are peers, so any
    combination is a valid configuration, and a source failing is a
    `ScanWarning`, not a dead daemon.
  - `MemStat` is deliberately **not** a source. It answers "how much memory is
    there", not "what did processes do", and the planner needs it to produce a
    budget — as a source it would disappear in a fanotify-only configuration
    and take prefetching with it. `CompositeScanner` reads it directly.
- `AdmissionPolicy`: decides which exes/maps enter the model.
- `ModelUpdater`: mutates stores given observations + admission policy.
- `Predictor`: produces exe/map scores (default: Markov predictor).
- `PrefetchPlanner`: converts scores + memstat into a prefetch plan.
- `Prefetcher`: executes a plan. `ConcurrentPrefetcher<S>` owns concurrency,
  the mincore pass, and report assembly; `NoopPrefetcher` accepts a plan and
  does nothing.
  - `FetchStrategy`: the syscall itself, and nothing else. `ReadaheadStrategy`,
    `MadviseStrategy`, `ReadStrategy`. Adding a backend means writing this one
    trait impl. `wants_uncached_ranges()` lets madvise keep its fused
    mmap+mincore rather than being handed pre-filtered ranges and mapping
    twice.
- `StateRepository`: persists snapshots (default: SQLite).
- `Clock`: abstracts time/sleep for deterministic tests.

## Persistence model

Persistence is snapshot‑based and keyed by external identifiers (paths), not
internal IDs. The SQLite repository stores:

- model time + last accounting time
- exes (path + runtime stats)
- maps (path + offset + length + update_time)
- exe_maps (exe_path + map_key)
- markov edges (exe_a + exe_b + time_to_leave + transition_prob + both_running_time)

Runtime‑only data (active set, prediction scores, memstat) is not persisted.

## Config system

- The config crate provides a typed `Config` and TOML merging.
- Config files are merged in order; later files override earlier values.
- `model.half_life` overrides `model.decay` for exponential smoothing.

See `docs/config.example.toml` for a complete example.

## Testing strategy

- **Unit tests**: policy logic, model invariants, etc.
- **Integration tests**:
  - `procfs_integration.rs`: real `/proc` scan of the current executable.
  - `engine_pipeline.rs`: deterministic pipeline test with injected components.
  - `engine_persists_and_loads_state`: sqlite round‑trip.

All tests should pass on Linux. The procfs test is required because Linux is the
target platform.

### Benchmarks (`cargo xtask`)

Separate from `cargo test` because most of these drop the page cache, which
needs root and slows the whole machine while they run.

```bash
cargo xtask gate              # fmt + clippy + tests. No root.
cargo xtask verify-residency  # each backend actually makes pages resident
cargo xtask bench backends    # throughput / CPU / residency comparison
cargo xtask bench startup     # real cold-start cost, with and without preheating
cargo xtask bench accuracy    # prediction learning curve on a synthetic workload
cargo xtask bench compare A B # diff two saved runs
cargo xtask residency --closure --drop-caches /usr/bin/ls   # diagnostic. No root
                                                            # unless --drop-caches.
```

Conventions worth preserving when adding to it:

- **Assert the cache is cold before measuring.** Without that check, a host
  where `drop_caches` silently does nothing reports "100% resident, very fast"
  as a pass. The threshold is deliberately loose (25%): on a live desktop,
  running processes re-fault their mapped libraries within microseconds, so a
  tight threshold blocks measurement entirely, while a cache that was not
  dropped sits near 100%.
- **Report residency next to throughput.** Ranked on speed alone, a backend
  that does nothing wins.
- **Median and MAD, not mean and stddev.** Cold-start timings carry occasional
  large outliers. Differences inside the combined MAD are reported as "within
  noise", never as improvements.
- **Never drop something silently.** Skipped targets, removed metrics, and
  partially-warm runs are all reported. A silently dropped metric makes a
  regression look like "no change".
- **`drop_caches` failing is a hard error**, never a fallback to a warm
  measurement — the resulting numbers would be indistinguishable from real ones.

## Development setup

1. Install `sqlx-cli`.
2. Add `.env` at repo root:

   ```bash
   DATABASE_URL="sqlite://./dev.db"
   ```

3. Create and migrate the dev DB:

   ```bash
   sqlx database create
   sqlx migrate run --source crates/orchestrator/migrations
   ```

4. When SQL changes, refresh offline data:

   ```bash
   cargo sqlx prepare --workspace
   ```

## Working conventions

- **No unsafe:** every module defaults to `#![forbid(unsafe_code)]`.
  Modules that require platform syscalls (e.g. `prefetcher.rs`, `priority.rs`)
  use `#![deny(unsafe_code)]` with targeted `#[allow(unsafe_code)]` blocks.
- **Logging:** use `tracing` macros (not `println!`).
- **Error handling:** avoid `unwrap`, use `Result<T, E>`.
- **Formatting/lints/tests:**

  ```bash
  cargo fmt --check --all
  cargo check --workspace --all-features
  cargo clippy --workspace --all-targets -- -D warnings
  cargo test --workspace --all-features
  ```

  Or all of it at once: `cargo xtask gate`.

## Design references

- `docs/ADR.md` contains the architectural decisions.
- `docs/preload-thesis.pdf` is the original 2006 description.
