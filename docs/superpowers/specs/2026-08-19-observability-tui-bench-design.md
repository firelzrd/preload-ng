# Observability, TUI and drop_caches Bench Harness

Date: 2026-08-19
Status: Implemented (2026-08-19)
Related: `docs/superpowers/specs/2026-08-18-fanotify-mount-monitoring-design.md`

## Background

preload-ng is a daemon that "predicts and warms the page cache", but at present it **has no way at all to measure whether it is helping**.

- `PreloadEngine::tick()` returns a `TickReport`, but `main.rs:66` only logs it once with `--once`; in resident operation it is discarded.
- The only way to see state while resident is SIGUSR1's `dump_status()` (`engine.rs:298`), whose output is two tracing log lines. It has only counts (exe/map/edge/active) and model_time.
- There is no mechanism to track whether prefetched data was actually used. `PrefetchReport` only says "how many maps and bytes were issued" plus a list of failures; **it does not know whether they hit**.

So when the model or planner is changed, there is no basis for judging whether things got better or worse. Continuing to "improve" in this state only piles guess on guess.

This design first builds a **yardstick**, then exposes it in a human-readable form (TUI) and a machine-runnable form (bench harness).

## Verified facts

The basis for implementation decisions. All confirmed in this repository or on real hardware (Linux 6.12.74-cachyos, 16 cores, 31 GiB RAM).

1. `cargo clippy --workspace --all-targets` **fails**. `const LOG2E: f32 = 1.442_695_04;` in `crates/orchestrator/src/math.rs:22` trips the deny-by-default `clippy::approx_constant`. The gate defined in DEVELOPING.md (`cargo clippy --all-targets -- -D warnings`) does not currently pass.
2. `marker_loop` / `mark_one` / `MarkState` in `crates/orchestrator/src/observation/fanotify/marks.rs` and `select_mark_targets` / `NodevSet` / `base_fs_type` in `mountinfo.rs` are fully implemented and tested, but **are not called from anywhere**. `fanotify/mod.rs:42` still sets a single `FAN_MARK_FILESYSTEM` on `/`. The 22 dead_code warnings come from this. The goal of the previous design (include mounts on other devices in monitoring) **is not achieved at run time**.
3. `SKIP_PREFIXES` in `reader.rs:11` was slated for removal in the previous design as "an ADR violation", but it is still there.
4. `let Some(fd) = event.fd() else { continue };` in `reader.rs:69` silently drops queue overflows. There is no counter and no log (same state as fact 9 of the previous design).
5. `Fanotify::init` in `mod.rs:26` lacks `InitFlags::FAN_UNLIMITED_QUEUE`. The queue length is limited to the default 16384.
6. `reader_loop(fan: Fanotify, ...)` takes `Fanotify` by value (`reader.rs:33`). `marker_loop(fan: Arc<Fanotify>, ...)` requires an `Arc` (`marks.rs:176`). For both to coexist they must be unified on `Arc<Fanotify>`. In `nix 0.31.1`, `Fanotify` is a struct holding one `OwnedFd` and auto-derives `Send + Sync`, and both `mark(&self, ..)` and `read_events(&self)` take `&self`, so sharing via `Arc` works without extra locking.
7. `GreedyPrefetchPlanner::plan()` (`planner.rs:57`) allocates the budget **without looking at the current contents of the page cache**. Maps that are already resident also consume budget. The actual I/O suppression is done by `uncached_ranges()` in `prefetcher.rs` at prefetch time, so **only the budget is wasted**. Once the budget runs out, useful maps that are not yet resident can be left out of the plan.
8. `sudo -n true` succeeds. `drop_caches` can be triggered unattended.
9. `MemStat` (`domain/memstat.rs`) has `total / available / free / cached / pagein / pageout`. The information the TUI needs for its memory display is already available.
10. crates.io is reachable. `ratatui 0.30.2` / `crossterm 0.29.0` / `serde_json 1.0.151` are available.

## Goals

- Make the engine's internal state observable uniformly, both in-process and out-of-process.
- Quantify prefetch **accuracy** so that the merit of model changes can be judged.
- Provide a TUI that lets a human follow the state in real time.
- Provide a reproducible automated bench using `drop_caches`, isolated from the normal tests.
- With the above in place, tune the model/planner based on measurements.

## Non-scope

- Export to external metrics systems such as Prometheus / OpenTelemetry. First solidify the in-house yardstick. `StatusSnapshot` supports serde, so adding this later is easy.
- Editing configuration from the TUI. Limited to reading and to operations equivalent to the existing signals (save, reload, pause).
- Rigorous measurement of the "perceived launch time" of GUI apps. Measuring until the window appears depends heavily on X11/Wayland. This design uses proxy metrics for I/O cost (wall time and major fault count).
- Support for platforms other than Linux.

## Design

### Overall structure

The TUI, IPC and bench all need to "read the engine's internal state". Giving each its own dedicated interface would triplicate the definition of state, so **a single snapshot type is built in one place and only the delivery paths differ**.

```
                    ┌──────────────────────────────┐
                    │  PreloadEngine::tick()       │
                    │  scan->update->predict->plan │
                    │  -> prefetch (time per stage)│
                    └───────────┬──────────────────┘
                                │ publish (every tick)
                    ┌───────────▼──────────────────┐
                    │ watch::Sender<StatusSnapshot>│  <- single source of truth
                    └───┬───────────┬──────────────┘
          ┌─────────────┘           └──────────────┐
   ┌──────▼───────┐            ┌───────────────────▼────┐
   │ embedded TUI │            │ Unix socket (NDJSON)   │
   │ --tui        │            │ status.sock            │
   └──────────────┘            └───────────┬────────────┘
                                ┌──────────▼───────────┐
                                │ preload-ng top       │
                                │ (separate process,   │
                                │  same rendering)     │
                                └──────────────────────┘
```

Why a `watch` channel: consumers need only "the latest state" and do not care about missing history. With `watch`, slow consumers cannot stall the engine (sending is always non-blocking and old values are overwritten). Sending succeeds even with zero consumers, so normal operation without the TUI pays no penalty.

The TUI rendering code is written once, and the `StatusSource` trait hides whether the source is a `watch::Receiver<StatusSnapshot>` or NDJSON from the socket.

### Phase 0 — Groundwork

Set up the preconditions for the automated tests that follow to act as gatekeepers.

1. Replace `math.rs:22` with `std::f32::consts::LOG2_E` (fact 1).
2. Wire up `marker_loop` so that fanotify mount monitoring actually runs (fact 2).
   - Change the signature of `reader_loop` to `Arc<Fanotify>` (fact 6).
   - Create an `Arc<Fanotify>` in `FanotifyWatcher::try_new()` and spawn two threads, reader and marker.
   - Leave the initial mark on `/` to the `marker_loop` rule "always mark the root superblock" and remove it from `try_new`. However, to avoid missing events before `marker_loop` finishes its initial enumeration, **`try_new` waits for the initial enumeration to complete before returning** (notified once over a `std::sync::mpsc` synchronous channel). The wait has an upper bound; if it is exceeded, a warning is emitted and startup continues.
   - Stop and join both threads in `Drop`.
3. Add `InitFlags::FAN_UNLIMITED_QUEUE` (fact 5).
4. Remove `SKIP_PREFIXES` from `reader.rs` and make `AdmissionPolicy` the single filter (fact 3, the ADR-0001 decision).
   - With the removal, the number of events the reader handles increases. `AdmissionPolicy` has a rejection cache governed by `policy_cache_ttl` / `policy_cache_capacity`, so the reject path drops to O(1).
   - Strip the `(deleted)` suffix on the reader side as well (the ADR's Observation contract).
5. Add a queue overflow counter (fact 4). Carry it in `StatusSnapshot` as `FanotifyStats { overflow: u64, marked_mounts: usize, buffered_exes: usize, buffered_maps: usize }`.
6. Fix the remaining clippy warnings so that `cargo clippy --workspace --all-targets -- -D warnings` passes.

**Tests**: much of 3-6 cannot be covered by the existing unit tests. Creating a `FanotifyWatcher` requires `CAP_SYS_ADMIN`, so verification of the wiring goes into Phase 5's `xtask verify fanotify` (run as root). The pure parts (`(deleted)` stripping) get unit tests.

### Phase 1 — Observability

Add a new `crates/orchestrator/src/status.rs`.

```rust
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct StatusSnapshot {
    pub schema_version: u32,
    pub scan_id: u64,
    pub model_time: u64,
    pub uptime_secs: u64,
    pub cycle_secs: u64,

    pub counts: Counts,            // exes, maps, edges, active
    pub memory: Option<MemoryView>, // MemStat + budget_bytes + planned_bytes
    pub timings: TickTimings,      // time per stage (microseconds)
    pub prefetch: PrefetchView,    // num_maps, total_bytes, failures, skipped_cached
    pub accuracy: AccuracyView,    // Phase 2
    pub top_exes: Vec<ScoredExe>,  // top N entries (path, score, map_count, bytes)
    pub admission: Option<AdmissionPolicyStats>,
    pub fanotify: Option<FanotifyStats>,
    pub backend: &'static str,     // prefetch backend actually selected
}
```

`schema_version` exists because `preload-ng top` may connect to a daemon of a different version. On mismatch the TUI warns explicitly.

`TickTimings` is collected in `tick()` by bracketing each stage with `Instant`. The existing `tick()` runs its 5 stages in sequence, so inserting the measurements is a local change.

Give `PreloadEngine` a `status_tx: watch::Sender<StatusSnapshot>` and publish at the end of `tick()`. Expose `pub fn status_rx(&self) -> watch::Receiver<StatusSnapshot>`.

N for `top_exes` is configurable via `StatusConfig { top_n: usize }`, default 20. Sending more than the TUI can display is wasted.

**Design note**: building a `StatusSnapshot` is a pure transformation from `Stores` and `Prediction`. Factor it out as a free function `fn build_snapshot(...) -> StatusSnapshot` and verify expected output from fixed input in unit tests. The engine only publishes.

**Tests**: unit tests for `build_snapshot` (counts, ordering of the top N, budget calculation). Add a check to `engine_pipeline.rs` that "status_rx is updated after a tick".

### Phase 2 — Prediction accuracy metrics

**This is the core of the design**. It measures "whether what was prefetched was actually used".

#### How to measure

fanotify picks up `FAN_OPEN`, so "files actually opened" are already observable. Match these against the set of prefetched files.

- Let **P(t)** be the set of paths of maps prefetched at tick *t*.
- Let **O** be the set of paths of opens reported by fanotify from tick *t+1* through *t+W*.
- **precision** = |P(t) ∩ O| / |P(t)| — the fraction of what was warmed that was actually used. Low precision means wasted I/O and budget.
- **recall** = |P(t) ∩ O| / |O ∩ E| — the fraction of what was used that had been warmed. E is the set of paths the admission policy accepts (= paths that could be prefetch targets at all).

The restriction to `O ∩ E` is because putting things that are out of scope from the start, such as `/proc` or config files, into the denominator would cap recall structurally, and the metric would stop moving.

#### Implementation

`crates/orchestrator/src/metrics/accuracy.rs`.

```rust
pub struct AccuracyTracker {
    window: VecDeque<PrefetchedBatch>, // P(t) per tick and its issue time
    horizon_ticks: usize,              // W. Default 5
    outcomes: VecDeque<TickOutcome>,   // (hits, prefetched, used, eligible_used) for the last N ticks
    history_len: usize,                // Default 120
}

impl AccuracyTracker {
    pub fn record_prefetch(&mut self, scan_id: u64, paths: impl Iterator<Item = Arc<Path>>);
    pub fn record_opens(&mut self, scan_id: u64, opened: &[(Arc<Path>, bool /* eligible */)]);
    pub fn view(&self) -> AccuracyView;
}
```

`P(t)` is held as a set of `Arc<Path>`. Paths are already interned, so copies are cheap. The window is cut at `horizon_ticks` because counting "something warmed 10 minutes ago was used now" as a hit makes precision look better than it really is.

`AccuracyView` reports a **rolling aggregate** rather than an instantaneous value:

```rust
pub struct AccuracyView {
    pub precision: f32,        // aggregate over the last history_len ticks
    pub recall: f32,
    pub hits: u64,
    pub prefetched: u64,
    pub wasted_bytes: u64,     // bytes warmed but not used
    pub sparkline: Vec<f32>,   // precision per tick (for the TUI)
}
```

`wasted_bytes` is reported because, at the same precision, "missed a small file" and "missed a huge file" have different costs.

#### Matching key

Prefetch works per `MapKey` (path + offset + length); fanotify opens are per path. **Match by path**. If several segments of the same file were prefetched, one open counts all of them as hits. This is intentional: what we want to measure is "whether the decision to warm that file was right".

#### Without fanotify

Without `CAP_SYS_ADMIN`, fanotify does not run and O is empty. In that case `AccuracyView` sets `available: false`, and the TUI and bench display "not measurable". **It is not displayed as 0%** — being unable to measure is not the same as an accuracy of 0.

**Tests**: `AccuracyTracker` is a pure struct into which time and paths are injected, so it can be fully verified with unit tests. Cover dropping out of the window, the eligible filter, and the boundaries of the rolling aggregate.

### Phase 3 — TUI

Add a new `crates/tui`. `ratatui 0.30` + `crossterm 0.29`.

#### Abstracting the source

```rust
#[async_trait]
pub trait StatusSource: Send {
    async fn next(&mut self) -> Option<StatusSnapshot>;
    fn control(&self) -> Option<&ControlHandle>; // Some only when embedded
}
```

- `EmbeddedSource` — wraps a `watch::Receiver<StatusSnapshot>`. Can send save, reload and pause via `ControlHandle`.
- `SocketSource` — reads NDJSON from the Unix socket one line at a time. `control()` is `None` (read-only).

If we later want to send control commands over the socket, implementing `SocketSource::control()` is all that is needed.

#### Screen layout

```
┌─ preload-ng ──────────── uptime 02:14:07 ─ cycle 20s ─ backend readahead ─┐
│ Memory  ████████████░░░░░░░░  17.2/31.4 GiB avail   budget 16.3 GiB       │
│ Plan    ██████░░░░░░░░░░░░░░   4.1 GiB planned      cached 3.1 GiB        │
├───────────────────────────────────────────────────────────────────────────┤
│ exes 412   maps 8,331   edges 24,102   active 37   fanotify 6 mounts      │
├─ Tick timings (ms) ───────────────┬─ Accuracy (rolling 120 ticks) ────────┤
│ scan     ██████████ 12.4          │ precision  78.2%  ▁▂▄▆▇▆▅▆▇█▇▆       │
│ update   ███ 3.1                  │ recall     61.4%  ▂▃▃▄▅▅▆▆▅▆▆▇       │
│ predict  ██████ 7.8               │ wasted     412 MiB                    │
│ plan     █ 1.2                    │ hits 3,201 / prefetched 4,094         │
│ prefetch ████████████████ 21.0    │                                       │
├─ Top predictions ─────────────────┴───────────────────────────────────────┤
│ score  exe                                          maps    bytes         │
│ 0.94   /usr/bin/firefox                              184     412 MiB      │
│ 0.87   /usr/lib/firefox/libxul.so                     12     198 MiB      │
│ ...                                                                       │
├─ Log ─────────────────────────────────────────────────────────────────────┤
│ 12:04:31 INFO  prefetch plan created selected=214 total_bytes=1.1GiB       │
└─ q quit  p pause  s save  r reload  1-4 focus  ? help ────────────────────┘
```

Key bindings: `q` quit / `p` pause (rendering only; the engine keeps running) / `s` save now / `r` reload config / `?` help. `s` and `r` are active only when there is a `ControlHandle`; otherwise the key is ignored and the reason is shown on the status line.

#### Log pane

The TUI has to take over tracing output. A custom `tracing_subscriber` `Layer` keeps the last N lines in a ring buffer, and the TUI reads from it. In TUI mode the `fmt` layer to stdout is removed (ratatui owns the terminal).

#### Terminal restore

To avoid leaving the terminal broken after a panic, `std::panic::set_hook` disables raw mode and leaves the alternate screen. The release profile sets `panic = "abort"`, but the hook runs before the abort.

**Tests**: render functions draw a fixed `StatusSnapshot` onto `ratatui::backend::TestBackend` and the buffer is compared against a snapshot. Number formatting (bytes, percentages, durations) is unit-tested as pure functions.

### Phase 4 — Status socket

`crates/cli/src/status_server.rs`.

- Path resolution: `/run/preload-ng/status.sock` as root, `$XDG_RUNTIME_DIR/preload-ng/status.sock` otherwise. If neither is available, the socket is not opened and only a warning is emitted (the daemon itself keeps running).
- Permissions: 0600. The directory is created as 0700. The state includes the list of paths of running processes, so other users must not read it.
- At startup, if a stale socket file exists, try to connect; if the peer is dead, delete the file. If it is alive, stop with an error (detects a duplicate instance).
- Protocol: one task per connection. Subscribe to a `watch::Receiver` and write one line with `serde_json` on every update (NDJSON). Clients whose writes stall are disconnected.
- Can be disabled with `[system] status_socket = true/false` (default true).

`preload-ng top` connects to this socket and runs the TUI with a `SocketSource`. On connection failure it exits stating the reason (no socket / no permission / version mismatch).

**Tests**: substitute the socket path with `tempfile` and make the round trip server start -> client connect -> snapshot received -> JSON parsed an integration test. No root needed.

### Phase 5 — Bench/test harness

Add a new `crates/xtask` and **exclude it from the workspace `default-members`**. If it were mixed into `cargo test --workspace`, it would require root and destroy the system-wide page cache.

#### Handling drop_caches

```rust
fn drop_caches() -> Result<()> {
    sync();                                   // write out dirty pages
    run("sudo", ["-n", "sysctl", "-w", "vm.drop_caches=3"])?;
    Ok(())
}
```

`sync()` is called first because dirty pages are not dropped by drop_caches. If they are not dropped, the "cold" assumption breaks.

If `sudo -n` fails, **stop with an explicit error**. Silently falling back to a warm measurement would record meaningless numbers as "measurement results".

#### `xtask bench startup`

Measures the startup I/O cost of real apps.

Target apps are specified in `bench/targets.toml` (by default, those present on the system are detected automatically). Each app is launched in a "quick exit mode" (`--version` is the most widely supported). Even so, the binary and all shared libraries are loaded via page faults, so this is a reasonable proxy for cold-start I/O cost.

Procedure per app per condition:

```
for trial in 1..=N:
    drop_caches()
    [warm condition only] prefetch preload-ng's predicted set
    t0 = now(); status = spawn(app, ["--version"]).wait(); t1 = now()
    rusage = getrusage(RUSAGE_CHILDREN)   // take ru_majflt
    record(t1 - t0, majflt_delta)
```

`ru_majflt` (number of major page faults) is collected alongside wall time because wall time is perturbed by other processes' I/O and by scheduling, while the major fault count directly counts "how many times data was fetched from disk", which makes it a stable metric.

Output is the median and MAD (median absolute deviation). The median is used instead of mean and standard deviation because cold-start measurements occasionally include large outliers that drag the mean.

#### `xtask verify residency`

Verifies prefetch correctness. Requires root; skipped in CI.

```
for backend in [readahead, madvise, read, fadvise]:
    drop_caches()
    assert residency of target files ≈ 0   // confirm drop_caches took effect
    prefetch(backend, target files)
    residency = mincore(target files)
    assert residency >= threshold
```

The preceding "residency ≈ 0" assertion is important. Without it, even if drop_caches failed, "100% residency" would be misjudged as success.

`fadvise` is an alias of `ReadPrefetcher` (`PosixFadvisePrefetcher`), but its implementation is a read loop, so there are effectively 3 backends. This duplication in the implementation is cleaned up in Phase 6.

#### `xtask bench backends`

Compares fill throughput and CPU time of each backend on the same corpus.

```
for backend in backends:
    drop_caches()
    t0, cpu0 = now(), getrusage(SELF)
    prefetch(backend, corpus)
    t1, cpu1 = now(), getrusage(SELF)
    residency = mincore(corpus)
    record(MB/s = corpus_bytes / (t1-t0), cpu = cpu1-cpu0, residency)
```

Reporting residency alongside is the key point. `readahead(2)` is an asynchronous hint, so it can be "fast but not actually filled". Looking only at throughput picks the wrong winner. `auto` in `main.rs:build_prefetcher` currently puts `readahead` first unconditionally, so this measurement verifies whether that is justified.

#### `xtask bench accuracy`

Collects the Phase 2 metrics on a synthetic workload.

1. Create a state DB in a temporary directory and start the daemon with a dedicated path rather than `--no-persist`.
2. Launch a sequence of apps (e.g. `A B C A B C ...`) repeatedly in a fixed order. Run enough rounds for the Markov model to learn.
3. Collect `AccuracyView` from the status socket and record the trend of precision / recall per round.

This yields a learning curve, so "did the model change speed up the ramp-up" and "did the final accuracy go up" can be looked at separately.

#### Storing and comparing results

- Save to `bench/results/<ISO8601>-<git-describe>.json`.
- Record host information alongside (kernel, CPU, amount of memory, fs type of root, whether storage is rotational). This prevents mistakenly comparing results from different machines.
- `xtask bench compare <A> <B>` outputs the difference. Regression thresholds are set per metric, and only changes larger than the noise width (MAD) are shown as "significant".

#### `xtask gate`

Runs `cargo fmt --check` -> `cargo clippy -D warnings` -> `cargo test --workspace` in order. The gatekeeper for keeping the state achieved in Phase 0. Needs no root, so it can be run at any time.

### Phase 6 — Measurement-driven improvements

Started only once Phases 1-5 are in place. Candidates visible at that point:

1. **The planner's budget is eaten by already-resident maps** (fact 7). If `GreedyPrefetchPlanner` consults mincore and consumes budget by "bytes not yet resident", the same budget picks up more non-resident maps. However, calling mincore in the plan stage raises planning cost, so decide while watching the plan stage time in Phase 1's `TickTimings`.
2. **Whether the `auto` backend selection is justified**. Depends on the results of `xtask bench backends`.
3. **Duplication between `ReadPrefetcher` and `PosixFadvisePrefetcher`**. The latter is a type alias of the former, and its name misrepresents the implementation.
4. **Prediction accuracy itself**. Tune while measuring with `xtask bench accuracy`.

Each improvement is presented with "how the `xtask bench` numbers moved before and after the change" as evidence. Changes that do not move the numbers are not merged.

## Added dependencies

| Crate | Version | Purpose | Added to |
|---|---|---|---|
| `ratatui` | 0.30 | TUI rendering | `crates/tui` |
| `crossterm` | 0.29 | Terminal control and input | `crates/tui` |
| `serde_json` | 1.0 | NDJSON | `crates/cli`, `crates/tui`, `crates/xtask` |

`ratatui` / `crossterm` go only into `crates/tui`; `orchestrator` does not depend on them. If the orchestrator depended on a terminal library, the daemon's dependencies would become unnecessarily heavy.

## Stages and verification

Completion criteria per phase:

| Phase | Completion criteria |
|---|---|
| 0 | `cargo clippy --workspace --all-targets -- -D warnings` passes, 0 dead_code warnings, fanotify actually marks multiple mounts |
| 1 | `build_snapshot` unit tests pass, and `engine_pipeline.rs` verifies that status is updated after a tick |
| 2 | `AccuracyTracker` unit tests pass (window drop-out, eligible filter, aggregate boundaries) |
| 3 | Render snapshot tests against `TestBackend` pass |
| 4 | Socket round-trip integration test passes (no root needed) |
| 5 | `xtask gate` passes, and `xtask verify residency` passes on real hardware |
| 6 | Each change can show a significant improvement with `xtask bench compare` |

## Post-implementation record

All phases were implemented. This records where the design-time assumptions and the measurements disagreed.

### Premises that were wrong

**Fact 7 (the planner's budget is eaten by already-resident maps) did not turn
out to be a problem in the form assumed.** Measured: 6448 candidates and 6448
planned, with only 0.29 GiB of a 10.88 GiB budget used. The budget was not a
constraint; what determined the size of the plan was the predictor. A fix that
only reflected residency in budget allocation would have changed nothing.

The same observation, however, revealed a different problem. 100% of the plan
was already resident, and the prefetch stage spent 90.2 ms of a 129.6 ms tick
just re-confirming "already loaded" (about 14 us per map for
mmap+mincore+munmap). This is what was actually fixed: a memory of residency
(`ResidencyCache`) brought the tick down to 29.2 ms.

`Counts::scored_maps` (the number of maps with a positive score) was added to
tell these apart. Without candidate and plan counts side by side, one cannot
distinguish whether the constraint is the predictor or the budget.

### Problems not known at design time

**`readahead(2)` and `madvise(MADV_WILLNEED)` were barely filling the page
cache.** `verify residency` caught this on its first run. The kernel clamps the
requested range to `max(bdi->io_pages, ra->ra_pages)` (`force_page_cache_ra` in
`mm/readahead.c`), so a single call reads only the first window. Measured on
this machine: 128 KiB. Because `auto` puts readahead first, prefetch was barely
working with the default configuration. The fix splits calls into window-sized
chunks on the caller side, and all 3 backends reached 100% residency.

**`fanotify_mark(2)` rejects O_PATH fds.** Premise I4 of the previous design was
wrong. The check is not in the fanotify code but inside `fdget()` (`fs/file.c:1123,
1135`). A correction was appended to the previous design document.

### Methodological limits

`bench startup` initially refused to measure because 85% was still resident after
`drop_caches`. `drop_caches` worked correctly; the cause was that the measurement
machinery itself (sudo, sysctl, xtask) immediately re-faulted libc and ld-linux.
This is a description of reality, not a flaw in the measurement, so instead of
failing, the bench measures "how cold it got" and reports it alongside the result.
For targets that did not fully cool, the speedup is shown as a lower bound.

### Measurements

| Metric | Before | After |
|---|---|---|
| fanotify marked mounts | 1 | 10 |
| readahead residency (30 files) | 9.3% | 100.0% |
| readahead throughput | — | 1463 MiB/s (read: 333) |
| prefetch stage time | 90.2 ms | 0.0 ms |
| whole tick | 129.6 ms | 29.2 ms |
| clang cold start | 1315 ms | 25 ms (52x) |
| node cold start | 375 ms | 19 ms (20x) |

## Open concerns

- ~~**fanotify load**~~: resolved. Pseudo filesystems are classified as nodev in
  `/proc/filesystems`, so `select_mark_targets` never marks them, and opens on
  `/proc` or `/sys` do not arrive as events. After marker_loop was wired up,
  `SKIP_PREFIXES` was mostly redundant. The measured scan stage is 6.9-10.0 ms,
  with no problematic increase compared with before the removal.
- **`bench startup` depends on `--version`**: a remaining constraint. Programs
  without it are excluded from the targets, and the report states that they were
  excluded. Binaries not on `sudo`'s `secure_path` (cargo / rustc in
  `~/.cargo/bin`, etc.) are also not found.
- **Absolute accuracy values**: `bench accuracy` values are from a synthetic
  workload, not accuracy in real use. Use them only as a relative metric for
  before/after comparisons.
- **Definition of recall**: it is "the fraction of opened eligible files that had
  been warmed", not "the fraction of files that were not in the page cache and
  worth warming that were warmed". On a machine with spare memory, much of the
  denominator is resident to begin with, so recall comes out structurally low.
  A more accurate metric would need a residency check at open time, and that
  measurement cost is hard to justify.
