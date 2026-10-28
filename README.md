# preload-ng

The [preload-rs](https://github.com/arunanshub/preload-rs)-fork that I wanted.

preload-ng is a daemon that monitors running processes, predicts which applications will be launched next, and prefetches their binaries and shared libraries into the page cache.  
This fork refines memory accounting, improves the prediction model, adds fanotify-based file monitoring, and makes prefetching reliable out of the box. It also adds the instrumentation to tell whether any of that is working: a terminal UI, a status socket, hit-rate metrics, and a `drop_caches`-based benchmark harness.

## Changes from upstream

### Refined memory budget calculation

- **Use MemAvailable instead of memfree/memcached**: Consolidated the separate `memfree` and `memcached` components into the kernel's single `MemAvailable` metric, avoiding potential double-counting of reclaimable memory.
- **Align units between procfs and planner**: The procfs crate returns bytes while the budget planner expects KB. Added the conversion so budget constraints behave as intended.

### Improved prediction model

- **A least-squares model, now the default** (`model.kind = "delta"`): Upstream's pairwise Markov chains combine each pair's evidence on its own, so two programs that predict the same thing count it twice, and nothing is learned from programs fanotify sees for only a few milliseconds. The `delta` model fits one linear map from the set of programs in use (running or seen this cycle) to the programs that come into use next cycle, by exact least squares with forgetting (`model.delta.memory`, 7 days of running time) and a prior worth one observation. Programs whose evidence of use fades below that prior leave the model, so the hundreds of one-off programs of a build do not pile up. It keeps a Cholesky factor up to date instead of solving from scratch, about 0.4 ms a cycle for 750 programs. `kind = "markov"` restores the chains; the fixes below apply to them.
- **Conservative fallback for insufficient correlation data**: The original returned `corr=0.0` when statistical data was sparse, which zeroed out prediction scores for newly observed executables. Now defaults to `f32::MIN_POSITIVE` so that Markov predictions are not over-weighted without evidence, while the base-probability floor (`1e-6`) and usage-frequency score still keep every observed executable as a prefetch candidate.
- **Score all observed exes by usage frequency**: Executables without Markov edges previously scored zero and were never prefetched. Added a base probability from `total_running_time / model_time` with a minimum floor, so every observed executable becomes a candidate.
- **Filter out zero-score maps**: Running executables receive score=0, which propagated to their maps. These zero-score maps were still included in the prefetch plan, wasting budget. Now filtered out before sorting so only positive-score candidates enter the plan.
- **Stable sorting with total_cmp**: Replaced `partial_cmp` with `total_cmp` for deterministic ordering regardless of NaN values.
- **Fix transition probability decay for unobserved states**: The branchless SIMD loop was applying `mix_tp` to all rows of the transition probability matrix on every state change, causing unobserved rows to lose probability mass over time. Now only the observed row uses `mix_tp`; other rows remain unchanged.

### Broader monitoring coverage

- **Denylist instead of allowlist for prefix defaults**: The original only prefetched files under `/usr/`, `/lib/`, and `/var/cache/`. Switched to a denylist that excludes `/proc/`, `/sys/`, `/dev/`, `/tmp/`, and `/run/`, allowing applications in `/home/`, `/opt/`, and other paths to be prefetched.
- **fanotify file-open monitoring**: `/proc/[pid]/maps` only captures memory-mapped files, and only of processes alive at scan time. Added a `FAN_OPEN` watcher, which sees the executables and libraries of programs too short-lived for a 20-second scan. Of the files a program merely *opens*, only executable formats are learned; see *Learn code from opens, not input* below. Falls back gracefully when `CAP_SYS_ADMIN` is unavailable.
- **Mark every disk-backed filesystem, and follow mount changes**: a single `FAN_MARK_FILESYSTEM` on `/` is a superblock-scoped mark, so nothing on another device — an external drive, a snap's squashfs — is ever observed. Mark targets are now chosen from the kernel's own `nodev` classification in `/proc/filesystems` instead of a hand-written denylist, and a marker thread follows `/proc/self/mountinfo` so devices mounted after startup are picked up. On the development host this took the number of monitored filesystems from 1 to 10. `fanotify_mark(2)` rejects `O_PATH` descriptors — the check is inside `fdget()`, not in fanotify's own code — so mount points are opened `O_RDONLY` on a throwaway thread with a timeout, which keeps an unresponsive FUSE mount from stalling the marker.
- **`FAN_UNLIMITED_QUEUE` and an overflow counter**: the default 16384-event queue silently dropped events, leaving holes in the observations with no log or metric to show for it.

### Observability

Nothing measured whether prefetching helped. `TickReport` was logged once under
`--once` and discarded during normal operation, and `SIGUSR1` printed four
counters.

- **`StatusSnapshot` published every cycle**: a single serde-capable
  representation of engine state — per-stage timings, memory and budget,
  counters, top predictions, admission and fanotify statistics — sent to a
  `tokio::sync::watch` channel. The TUI, the status socket, and the benchmarks
  all read it, so there is one definition rather than three.
- **Prefetch hit-rate metrics**: correlates what was prefetched against what
  fanotify subsequently saw opened. *precision* = of the files warmed, how many
  were used; *recall* = of the eligible files opened, how many had been warmed.
  Recall's denominator is restricted to paths the admission policy accepts,
  otherwise `/proc` reads inflate it structurally and the metric stops moving.
  *recall_executable* restricts it further to opens of executable formats, the
  only opened files the model learns, so data files read as input do not count
  as misses.
  When fanotify is unavailable it reports "unavailable" rather than 0%, because
  "cannot measure" and "nothing hit" are different facts.
- **Terminal UI**: `preload-ng --tui` runs the daemon with the UI attached;
  `preload-ng top` attaches to one already running. Both render the same code,
  so the two cannot drift apart.
- **Status socket**: newline-delimited JSON at `/run/preload-ng/status.sock`
  (mode 0600 inside a 0700 directory — it lists the paths of running
  executables). Any line-reading tool can consume it.
- **`cargo xtask` benchmark harness**: `drop_caches`-based measurement of
  backend correctness, backend performance, real application cold-start cost,
  and the prediction learning curve. Kept out of `cargo test` because it needs
  root and disturbs the whole machine.

### Reliable prefetching

- **Stop when memory runs short while reading**: The plan is sized to the memory budget when the cycle starts, but reading from slow storage takes time, and a program that allocates quickly can fill memory meanwhile. The prefetcher now reads in score order and checks the budget again after it has read 1/16 of what the last check found, and stops when nothing is left; maps it did not reach are reported as such, not counted as prefetched. Checking by share rather than per map keeps the checks to about `16 ln(budget / read size)`, a few hundred to drain 15 GiB. Each share, capped at `prefetch_segment_mib` (256 MiB) so that memory is looked at again within seconds even on a slow disk with a large budget, is also a segment read in disk order: on a rotating disk the maps of one segment are sorted by their physical position (`FIEMAP`), which read 578 MiB of cold files on a 2 TB HDD 2.2x faster than score order (49 vs 22 MiB/s), while the order between segments stays the score's.
- **Check residency with cachestat(2), a file at a time**: Each planned map used to be handed to the thread pool on its own and checked with an mmap/mincore/munmap round trip. Maps are now grouped by file (opened once), checked with one `cachestat(2)` call each (Linux 6.5; `mincore` remains the fallback and still narrows partly cached ranges), and handled by a few workers for the whole plan. Executing a plan of 1,427 resident maps fell from 19.5 ms to 4.1 ms.
- **Chunk hint syscalls to the device readahead window**: `readahead(2)` and `madvise(MADV_WILLNEED)` both reach `force_page_cache_ra()`, which *clamps* an oversized request to `max(bdi->io_pages, ra->ra_pages)` rather than splitting it (`mm/readahead.c`). A single call for a whole file therefore reads only the first window — measured at 128 KiB on a host with `read_ahead_kb=4`, `max_sectors_kb=128`. Verified with the harness: before the fix both backends moved residency from 4.8% only to 9.3%, while `read()` reached 100%. Since `auto` picks `readahead` first, the default configuration was prefetching almost nothing. Both backends now walk the range in window-sized steps, reading the window from sysfs and caching it per device. After the fix all three backends reach 100% residency and `readahead` is 4.4x faster than `read` (1463 vs 333 MiB/s) with less CPU.
- **Switchable prefetch backends**: The original used `posix_fadvise(WILLNEED)`, an async hint the kernel may ignore under memory pressure. Now offers three backends—`readahead(2)` (async, no userspace buffer copy), `mmap+madvise(MADV_WILLNEED)`, and 128 KiB chunked `read()` (guaranteed page-cache fill)—with an `auto` mode (default) that probes and selects the fastest available. All backends apply `POSIX_FADV_SEQUENTIAL` for readahead optimization.
- **Skip re-checking maps known to be cached**: `mincore` prevents redundant I/O, but the check itself costs an mmap/mincore/munmap round trip per map (~14us). Measured on a trained model, that was 90.2ms of a 129.6ms cycle spent confirming that all 6448 planned maps were already resident and fetching nothing. Residency observations are now remembered for `residency_ttl_cycles` (default 5) and dropped early whenever available memory falls by more than 12.5%, since eviction only happens under pressure. Cycle cost fell to 29.2ms.
- **Skip cached pages**: Before prefetching, pages already resident in memory are detected (`cachestat`, then `mincore` for partly cached ranges) and skipped, eliminating redundant I/O.
- **Purge stale maps on prefetch failure**: When a prefetch fails, the file is checked for existence and removed from the store if missing. Prevents accumulation of obsolete entries after package updates.
- **Purge maps denied by mapprefix policy on startup**: Maps persisted in the state DB were loaded unconditionally, so changing the mapprefix exclusion list had no effect until prefetch failure. Now the admission policy is applied immediately after restoring the snapshot.

### Performance optimizations

- **fanotify events dropped in the kernel**: A build opens the same headers thousands of times; during a kernel compile the daemon saw 84,000 open events a second and spent most of a core resolving them, 99% for files it never learns. Once a file has been seen in a cycle and is not an executable, an evictable ignore mark (`FAN_MARK_IGNORE | FAN_MARK_EVICTABLE`, Linux 5.19; never a mark that pins the inode) makes the kernel drop its further opens before creating an event, and the marks are cleared at each cycle so the next cycle reports the file again. What the reader does per event is also cut: `fstat` on the event's descriptor instead of `stat` on its path, `pread` on it instead of duplicating it, and the path, executable check and opener's exe remembered per file and per process. Opening 2,000 files over and over from another process: 1.2 million events and 4.6 s of reader CPU in 5 s became about 2,300 events and 0.02 s.
- **Score classes of maps, not maps**: A map's score depends only on the set of programs that use it, and few such sets exist (300,817 maps in 928 classes on a production state DB, most of them files one recursive grep had read). The exe-map index keeps the classes up to date as maps are attached and removed, each class holding its members and their lengths as parallel arrays. Scores are derived once per class from exe scores laid out as a dense array, the planner sorts the classes and walks their arrays, deciding blocks of eight maps at once from their sum and minimum, and residency is tested against a bit per slot rather than a hash table. Deriving fell from 37.5 ms to 7 µs a cycle and planning from 5.5 ms to 0.2 ms.
- **Differential procfs scanning**: Only re-reads `/proc/[pid]/maps` when the process set changes, reducing read syscalls by ~80%.
- **FxHashMap/FxHashSet**: Replaced standard HashMap/HashSet with FxHash variants for 2–5x faster hashing on integer keys.
- **Arc\<Path\> interning**: Shared path references use `Arc<Path>` for O(1) clone instead of copying `PathBuf`.
- **SIMD-friendly Markov updates**: Branchless transition probability updates, 4-lane parallel accumulators for map score aggregation, and AoS-to-SoA layout conversion for cache efficiency.
- **fast_exp_neg()**: Range-reduction + 5th-order polynomial approximation (~20 ns → ~3–5 ns per call).
- **fp16 storage**: MarkovEdge fields (`time_to_leave`, `transition_prob`) and Prediction scores stored as f16, halving per-entry memory. F16C SIMD batch conversion via the `half` crate; persisted as f64 JSON so a model's state stays readable with `sqlite3`.
- **SQLite persistence tuning**: Batch INSERT with prepared statement reuse, WAL mode, `synchronous=NORMAL`, `mmap_size=256 MB`, `cache_size=8 MB`.
- **target-cpu=native build**: Enables AVX2/FMA/BMI2 instruction sets via `.cargo/config.toml`.
- **Poll-based fanotify**: Replaced fixed-sleep polling with `poll(2)` for lower latency event delivery.

### Better defaults

- **Default state_path**: Defaults to `$XDG_CACHE_HOME/preload-ng/state.db` (typically `~/.cache/preload-ng/state.db`). Learned data persists across restarts without any configuration.
- **Lower default minsize from 2 MB to 100 KB**: The original 2 MB threshold excluded statically-linked Go/Rust binaries and smaller GUI apps. 100 KB filters out trivial utilities while covering more real applications.
- **nice(19) & ionice IDLE class**: The daemon automatically sets CPU priority to the lowest (`nice 19`) and I/O scheduling to `IOPRIO_CLASS_IDLE` at startup, ensuring prefetch I/O only runs when no other process needs disk.
- **prefetch_concurrency = 1**: Default to single-worker prefetch to minimize I/O contention. Commenting the line out does not switch to all CPU cores — an omitted key keeps the default of 1. Set a number to go wider.

### Operational improvements

- **Graceful shutdown on Ctrl+C during sleep**: The inter-tick sleep is now wrapped in `tokio::select!` with a cancellation token, so SIGINT is handled immediately instead of waiting for the cycle to complete.
- **Distinguish "is running" from "was observed"**: every `ExeSeen` marked an executable as running, including those from fanotify. But fanotify reports a *file open*, not a live process — `git --version` is gone 5 ms later. Running executables score zero, on the assumption that they are already in memory, so the programs preload-ng should help most (short-lived, frequently launched) were the ones it never warmed. `ExeSeen` now carries an origin, and only `proc_maps` marks an executable running; both origins still feed the active set, which asks a question fanotify can answer. Settled recall rose from **38.1% to 63-67%** across two runs, precision unchanged at 100%, tick time unchanged.
- **Show what is not being warmed**: `recall` alone cannot tell a coverage gap from a file that could never be prefetched. `AccuracyView::top_uncovered` lists the most frequently opened files that were cold, `StatusSnapshot::top_maps` lists the highest-scoring maps and whether each made the plan, and `PrefetchView::skipped_resident_maps` separates "nothing to warm" from "everything is already warm". `SIGUSR1` prints the uncovered list.
- **Count an already-warm file as covered**: the planner correctly drops maps it knows are resident, but those never reached the accuracy tracker, so every open of them counted as a recall miss — the optimisation was lowering its own score. Resident skips now match for recall while staying out of the precision denominator.
- **Give the benchmark a cycle to predict in**: `bench accuracy` settled for `cycle + 1` seconds between rounds. An executable that has just run is recorded as *running* on the next tick (fanotify observed its opens), and running executables score zero, so the model never saw a tick where the workload was stopped — it was measuring "no opportunity to predict", not "predicted badly". Settling for two cycles raised settled recall from 26.2% to 38.1% with candidates present on every round instead of one in five.
- **Prefetch worked only as root**: every file was opened with `O_NOATIME`, which `open(2)` refuses with `EPERM` unless the caller owns the file or holds `CAP_FOWNER`. Every system library is owned by root, so a non-root daemon planned maps every cycle and failed to warm a single one. Measured with `cargo xtask bench accuracy` under `CAP_SYS_ADMIN` as an ordinary user: settled recall went from **0.3% to 28.6%** once `O_NOATIME` falls back, with precision at 100% (26/26). The flag is still requested first — it is worth having for a daemon touching thousands of files — but a single `EPERM` is taken as proof that this process lacks `CAP_FOWNER`, and it is not requested again.
- **Make a totally failed plan loud**: the failure above hid because per-map failures were logged at `debug!` and the TUI never displayed `failures` at all. The engine now warns when an entire plan fails (and reports recovery), and the memory panel shows `FAILED 33/33`.
- **Report the processes it cannot read**: `/proc/[pid]/exe` and `/proc/[pid]/maps` for another user's process are governed by a `PTRACE_MODE_READ_FSCREDS` check, so a non-root daemon never sees them and their programs never enter the model. Those processes were skipped with a `debug!` line and no counter anywhere, leaving no way to find out why an application was never warmed. `procfs` now reports `userspace_pids` and `unreadable_pids`, logs a one-line summary on the first scan, and `preload-ng top` shows `unreadable 71/229`. Kernel threads are excluded — they have no executable and no file-backed maps, and counting them would bury the real gap under a much larger number (473 processes on the development machine, 251 of them kernel threads).
- **Learn code from opens, not input**: every file fanotify saw opened became a map of the executable that opened it. A single recursive `grep` over `$HOME` put **5.97 million** files into the model as maps of `/usr/bin/grep`; with 6.04M maps a tick took 2.1 s (1.4 s of it deriving map scores), the daemon held 2.1 GB, and the state database grew to 3.4 GB plus a 2.3 GB WAL — for files that would never be read again. The cause is not the scanner but the rule: a file opened as *input* (a search target, a document, a log) depends on the arguments, not on the executable, so it cannot be predicted from the executable at all. Even without grep, 87% of opened-file maps were not ELF, totalling 111 GiB against 31 GB of RAM. Opened files now enter the model only if they are an executable format, judged by the same mark the loader itself uses: the magic for ELF (kernel, `ld.so`) and MZ (PE and DOS: Wine/Proton, .NET), read from the fanotify event's own descriptor, and the name for `.jar` (the JVM picks its class path by file name) and `.asar` (Electron looks for `resources/app.asar`). PE has to be there because Wine maps only the first 4 KiB of a PE whose sections are not page-aligned — most third-party applications and games — and reads the rest into anonymous memory (a 2 MB `MediaCoder.exe` showed a single 4096-byte mapping), so `/proc` never sees the code. `.py`, `.pyc`, `.js` and `.class` are left out: a shared interpreter reads them according to its arguments, which the executable does not predict. Mapped files (`/proc/[pid]/maps`) are learned whatever their type — fonts, icon caches and `locale-archive` are resources the program itself chooses, and a process's address space bounds them. No threshold is involved. `preload-ng top` shows how many opens were not learned (`unlearned`) next to the recall over executable formats (`exec`).
- **Shutdown on `SIGTERM`, not just `SIGINT`**: only Ctrl+C was handled, so `systemctl stop`, a reboot, or any service-manager stop killed the daemon outright and skipped the save — losing up to `system.autosave` (default one hour) of learning every time. Stopping it by hand from a terminal never showed the bug.

## Usage

See [GUIDE.md](./GUIDE.md).

Installing the daemon as a service is `cargo xtask install` (systemd units, unit
audit, downgrade guard, uninstall): see [docs/packaging.md](./docs/packaging.md).

## Configuration

An example configuration is available at [docs/config.example.toml](./docs/config.example.toml).

## Development

See [CONTRIBUTING.md](./CONTRIBUTING.md) and [DEVELOPING.md](./DEVELOPING.md).

## License

Apache-2.0
