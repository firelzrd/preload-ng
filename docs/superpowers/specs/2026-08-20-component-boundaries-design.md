# Fixing internal boundaries: composing observation sources and separating fetch strategies

Date: 2026-08-20
Status: Accepted
Related: `docs/superpowers/specs/2026-08-19-observability-tui-bench-design.md`

## Context

This is **#1** of four parts leading to a plugin API (replacing monitoring and
prediction with external processes, and adding static prefetch backends). It is
the groundwork for the rest.

| # | Content | Depends on |
|---|---|---|
| **1** | **Fixing internal boundaries** (this document) | - |
| 2 | Static plugins (prefetch registry) | 1 |
| 3 | Out-of-process plugins (monitoring) | 1 |
| 4 | Out-of-process plugins (prediction) | 1, 3 |

This document exposes no external API. It only moves component boundaries to the
right place while keeping existing behaviour. It brings three concrete gains on its
own (fanotify-only operation, removal of duplication, fewer opens), so it stands on
its own even if #2 and later are never done.

## Verified facts

All checked against the current code of this repository (`dd3deec`).

1. `ProcfsScanner` holds `fanotify: Option<Arc<FanotifyWatcher>>`
   (`procfs_scanner.rs:36`). Its name says procfs, but it carries fanotify. The only
   configurations available are "procfs only" and "procfs + fanotify"; neither
   fanotify alone nor a third source can be added without editing this struct.
2. The `Scanner` trait has `fanotify_stats() -> Option<FanotifyStats>`
   (`observation/mod.rs:28`). A trait meant to be generic carries the name of a
   specific implementation. The same holds for `StatusSnapshot.fanotify`
   (`status.rs`).
3. **A failure to read a source terminates the daemon.** When
   `procfs::process::all_processes()?` in `ProcfsScanner::scan` returns `Err`,
   `Scanner::scan` returns `Err`, which goes through the `?` in
   `PreloadEngine::tick()`, makes `run_until` exit with `Err`, and `main` exits. A
   transient procfs read failure brings down the resident daemon.
4. `prefetcher.rs` is 832 lines. `execute_concurrent` (from line 672) and
   `execute_concurrent_whole` (from line 589) differ only in whether the closure does
   its own mincore; task expansion, concurrency control, report assembly and
   `fully_resident` collection are written twice.
5. **The same file is opened several times.** `execute_concurrent` opens it once
   inside `uncached_ranges()` (`prefetcher.rs:481`), then `do_readahead` / `readahead`
   opens it again for each non-resident range (`prefetcher.rs:186`, `:270`). A file
   with N ranges is opened N+1 times.
6. `ReadPrefetcher::readahead` calls `file.seek()` and then `read()`
   (`prefetcher.rs:190`). With positional reads (`read_at`) the seek is unnecessary.
7. The name `ObservationSource` is already used by an enum
   (`observation/event.rs`, the origin tag of `MapSeen`, with values `ProcMaps` /
   `FileOpen`).
8. There are currently 226 tests. All changes in this document move internal
   structure, so the existing tests serve as regression detectors as they are.

## Goals

- Put sources (procfs / fanotify / future plugins) side by side as equals, so the
  daemon can run with any combination of them.
- Keep the daemon from going down when one source fails (fact 3).
- Separate the prefetch fetch strategy (the syscall itself) from the execution
  machinery (concurrency control, mincore, aggregation), and remove the duplication
  (fact 4).
- As a by-product of the above, reduce the number of opens (fact 5).

## Non-goals

- Communication with external processes, and starting and supervising plugins.
  Covered by #3 and #4.
- The static plugin registry and name resolution from configuration. Covered by #2.
- Adding new sources or new fetch strategies. This document only moves the existing
  2 sources and 3 strategies.
- Splitting up the predictor and the planner. There is only one implementation of
  each right now, and adding seams before it is decided what goes into them would be
  speculative generalisation.

## Design

### Naming

Resolves the collision in fact 7.

| Item | Before | After | Reason |
|---|---|---|---|
| Enum for the origin | `ObservationSource` | `ObservationOrigin` | A marker for "where the event came from" |
| `MapSeen` field | `source` | `origin` | Same as above |
| Source trait | (none) | `ObservationSource` | The **component** that produces events |

The words are split by role: the component is a source, the marker is an origin. The
enum was added the day before and has few uses, so the migration cost is small.

### Composing sources

```rust
pub trait ObservationSource: Send + Sync {
    /// Returns the events this source observed.
    ///
    /// Does not include `ObsBegin` / `ObsEnd` / `MemStat`. The composer adds the frame.
    fn collect(&mut self, time: u64, scan_id: u64) -> Result<Vec<ObservationEvent>, Error>;

    /// Name for diagnostics. Shown in logs and in `StatusSnapshot`.
    fn name(&self) -> &str;

    /// Statistics such as dropped events.
    fn stats(&self) -> Option<SourceStats> {
        None
    }
}
```

There are two implementations.

- `ProcfsSource` - scans `/proc` and emits `ExeSeen` and `MapSeen{origin: ProcMaps}`.
  It is what remains of the current `ProcfsScanner` after removing fanotify, framing
  and memstat. The incremental-scan cache (`CachedProcess` / `map_rescan_interval`)
  stays here.
- `FanotifySource` - wraps `FanotifyWatcher` and returns the result of `drain()`.

The composition is `CompositeScanner`.

```rust
pub struct CompositeScanner {
    sources: Vec<Box<dyn ObservationSource>>,
}

impl Scanner for CompositeScanner {
    fn scan(&mut self, time: u64, scan_id: u64) -> Result<Observation, Error> {
        // ObsBegin -> each source in registration order -> MemStat -> ObsEnd
    }
}
```

Event order is made deterministic by registration order. If the order varied, model
updates would not be reproducible and tests could not be written.

#### MemStat is not replaceable

`CompositeScanner` reads it from `/proc/meminfo` itself and always emits it exactly
once.

There are two reasons not to treat it as a source. First, it answers a different
kind of question: not "what did processes do" but "how much memory is there now".
Second, without it `GreedyPrefetchPlanner` cannot compute a budget and the plan is
empty (`PrefetchPlan::empty()` when `memstat` in `engine.rs` is `None`). If it were a
source, prefetch would stop the moment a fanotify-only configuration was chosen. A
precondition is not a replaceable component.

#### Failure isolation

When `collect` returns `Err`, the other sources still run. The failure is put on
`ObsEnd` as `ScanWarning::SourceFailed { source, reason }`, and the tick itself
succeeds.

This is also the fix for fact 3. Currently a transient procfs read failure terminates
the daemon. When one source goes down, observation only shrinks; that is no reason to
stop prefetching.

So that the same warning does not appear every tick and fill the log,
`CompositeScanner` keeps a consecutive-failure count per source, logs the first one
at `warn!` and later ones at `debug!`. On recovery it reports once at `info!` (the
same approach as `enumerate_failures` in `fanotify/marks.rs`).

#### Generalising statistics

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceStats {
    pub name: String,
    /// Number of events emitted in the latest tick.
    pub events_emitted: u64,
    /// Number dropped. fanotify queue overflow; in future, plugin disconnects and so on.
    pub events_dropped: u64,
    /// Source-specific values. For fanotify, marked_mounts and so on.
    pub detail: BTreeMap<String, u64>,
}
```

`Scanner::fanotify_stats()` is replaced by `Scanner::source_stats() -> Vec<SourceStats>`,
and `StatusSnapshot.fanotify: Option<FanotifyStats>` by
`StatusSnapshot.sources: Vec<SourceStats>`.

`events_dropped` is a first-class field because drops are holes in the observation,
meaning the denominator of the accuracy metrics is missing. It means the same thing
whatever the source. Specific values such as `marked_mounts`, on the other hand, go
into `detail`, so the generic type does not take on the vocabulary of a specific
implementation.

The TUI model line iterates over these (for example:
`procfs 1247  fanotify 3183 (drop 5, mounts 10)`). **When #3 adds plugin sources,
they appear without any change on the TUI side.**

### Separating fetch strategies

```rust
pub trait FetchStrategy: Send + Sync + 'static {
    /// Loads `[offset, offset+length)` of `file` into the page cache and
    /// returns the number of bytes actually fetched.
    fn fetch(&self, file: &File, offset: i64, length: i64) -> io::Result<u64>;

    fn name(&self) -> &'static str;

    /// Whether to leave narrowing down to non-resident ranges via mincore to the executor.
    ///
    /// `madvise` can do the mincore inside its own mmap, so it returns `false`.
    /// Returning `true` would mmap twice.
    fn wants_uncached_ranges(&self) -> bool {
        true
    }
}
```

There is one executor.

```rust
pub struct ConcurrentPrefetcher<S: FetchStrategy> {
    strategy: S,
    concurrency: usize,
}
```

Responsibilities of `ConcurrentPrefetcher`:

1. Expand `(MapId, MapKey, path, offset, length)` from the plan
2. Open the file **only once** (fix for fact 5)
3. If `wants_uncached_ranges()` is true, narrow down with `uncached_ranges` and call
   `fetch` per range. If false, call it once for the whole range and trust the
   returned byte count
4. Run it with `spawn_blocking` + `buffer_unordered(concurrency)`
5. Assemble the `PrefetchReport` (`fetched_bytes` / `skipped_cached_bytes` /
   `fully_resident` / `failures`)

Only the syscall itself is left in the strategies.

- `ReadaheadStrategy` - `libc::readahead` in steps of the readahead window
- `MadviseStrategy` - mmap + mincore + `madvise(WILLNEED)` (fused version)
- `ReadStrategy` - `posix_fadvise(SEQUENTIAL)` + positional reads

`uncached_ranges` is also changed to take `&File` and stops doing its own open.

#### Number of opens

As fact 5 says, a file with N non-resident ranges is currently opened N+1 times.
Passing `&File` makes it 1. An open with `O_NOATIME` takes about 2 microseconds, so
under the measured conditions of 6448 maps, most with one range, this saves a dozen
or so milliseconds per tick. It is not large, but it comes free with removing the
duplication.

#### Switching to `read_at`

`ReadStrategy` stops using `seek` + `read` and uses `FileExt::read_at` (fact 6). Not
only does the seek syscall disappear, but sharing `&File` across several tasks causes
no contention over the file position. Once we move to a shared `&File`, APIs that
hold a position cannot be used.

### The `Prefetcher` trait stays

The boundary as seen from the engine remains `Prefetcher`. `ConcurrentPrefetcher<S>`
implements it and delegates `name()` and `performs_io()` to the strategy.
`NoopPrefetcher` stays as a separate implementation (the only one whose
`performs_io()` returns `false`).

`Prefetcher` is not removed in favour of `FetchStrategy` alone because
`NoopPrefetcher` has a behaviour, "accept the plan but do nothing", that a per-range
strategy cannot express. Also, the #2 registry will return a `Prefetcher`.

### Assembling the configuration

`crates/cli/src/main.rs` assembles the sources.

```rust
let mut sources: Vec<Box<dyn ObservationSource>> = Vec::new();
if config.system.doscan {
    sources.push(Box::new(ProcfsSource::new()));
}
if config.system.fanotify && let Some(watcher) = FanotifyWatcher::try_new() {
    sources.push(Box::new(FanotifySource::new(watcher)));
}
```

This makes `doscan = false` + `fanotify = true` a meaningful configuration.
Currently, `doscan = false` makes `tick()` skip observation altogether, so events are
discarded even when fanotify is running.

When there are zero sources, a warning is emitted. The tick runs without observation,
but the model stays empty forever and no prefetch happens. It is better to be
noticed than to keep running silently.

## Stages and verification

| Stage | Content | Done when |
|---|---|---|
| A | Rename the enum to `ObservationOrigin` | The existing 226 tests pass |
| B | `ObservationSource` trait and `ProcfsSource` / `FanotifySource` / `CompositeScanner` | Unit tests for composition, ordering and failure isolation |
| C | Generalise to `SourceStats` and reflect it in the TUI | Rendering tests check a line per source |
| D | `FetchStrategy` and `ConcurrentPrefetcher` | Unit test that both paths produce the same report |
| E | Check on real hardware | `xtask verify-residency` is 100% for all 3 strategies, `xtask gate` passes |

Commit at each stage. B and D are independent, so their order may be swapped.

### Tests

Newly needed:

- `CompositeScanner` emits in the order `ObsBegin` -> each source (registration
  order) -> `MemStat` -> `ObsEnd`
- When one source returns `Err`, the other sources' events remain, the tick itself
  succeeds, and `ObsEnd` carries `SourceFailed`
- With zero sources, the `ObsBegin` / `MemStat` / `ObsEnd` frame is still emitted
- For consecutive failures, only the first log is raised to `warn`
- `ConcurrentPrefetcher` produces the same `PrefetchReport` (`fetched_bytes` /
  `skipped_cached_bytes` / `fully_resident`) for the same input whether
  `wants_uncached_ranges` is true or false
- A fully resident file goes into `fully_resident` and `fetched_bytes` is 0

Existing tests that act as regression detectors: all 226. In particular
`engine_pipeline.rs`, `status_snapshot.rs`, `prefetcher_integration.rs` and
`procfs_integration.rs`.

On real hardware, check `xtask verify-residency` (100% residency for all 3
strategies) and `xtask bench backends` (readahead stays faster than read).

## Open concerns

- **`Arc<FanotifyWatcher>` in `FanotifySource`**: `FanotifyWatcher` joins its thread
  in `Drop`. `CompositeScanner` owns the `Box<dyn ObservationSource>`, so ownership
  is plainly a single line. There is no longer any need for `Arc`, but changing the
  signature of `try_new`, which returns `Option<Arc<Self>>`, is left outside the
  scope of B.
- **Meaning of the `doscan` / `fanotify` config keys**: since they now express
  whether a source is present, their meaning shifts from "whether to scan" towards
  "whether to use this source". Renaming the keys would break compatibility, so this
  document does not do it and only updates the description in GUIDE.md. When #3 adds
  plugin sources, there is room to move to an array form such as
  `[[system.source]]`.
- **Free-form `SourceStats.detail`**: since it is not constrained by a type, the TUI
  has no choice but to display unknown keys as they are. This is accepted as the
  price of keeping specific-implementation vocabulary out of the generic type.
