# preload-ng Guide

This guide is for end users. It explains how to run preload-ng, how
configuration works, and what each setting does.

## What preload-ng does

preload-ng watches the programs you run and learns which binaries and shared
libraries are likely to be used next. It then prefetches those files into memory
so program startup feels faster. It is designed for Linux systems.

## Quick start

1. Copy the example config:

   ```bash
   cp docs/config.example.toml config.toml
   ```

2. Run preload-ng:

   ```bash
   cargo run -p cli --
   ```

3. Increase verbosity if you want more logs:

   ```bash
   cargo run -p cli -- -v
   ```

## Command-line flags (succinct)

- `-c, --config FILE` Load a single config file (and optional `--config-dir`).
- `--config-dir DIR` Load additional `.toml` files from a directory.
- `-s, --state FILE` Override the state database path.
- `--once` Run a single tick and exit.
- `--no-persist` Disable persistence entirely.
- `--no-prefetch` Disable prefetch I/O (observe/predict only).
- `--tui` Run the daemon with an attached terminal UI (see below).
- `--status-socket PATH` Override the status socket path.
- `-v, --verbose` Increase log verbosity (`-v`, `-vv`, `-vvv`).

Subcommand:

- `top` Attach to an already-running daemon and watch it (see below).

## Watching what it is doing

preload-ng has a terminal UI. Two ways in:

```bash
# Run the daemon with the UI attached. Logs go to the UI's log pane.
preload-ng --tui

# Attach to a daemon that is already running (e.g. under systemd).
preload-ng top
```

Both show the same screen:

```
┌ status ──────────────────────────────────────────────────────────────────┐
│preload-ng  v0.3.5  uptime 00:01:05  cycle 5s  backend readahead  tick #14│
┌ memory ──────────────────────────────────────────────────────────────────┐
│█████████████████████████used 18.4 GiB / 30.7 GiB  avail 12.2 GiB         │
│██          plan 224.7 MiB / budget 10.1 GiB  fetched 0 B  already cached │
┌ model ───────────────────────────────────────────────────────────────────┐
│exes 151  maps 7760  cand 149→76  edges 11325  active 151  mounts 10      │
┌ tick timings ────────────────┐┌ prefetch accuracy ───────────────────────┐
│scan     ██████████    10.0 ms││precision  100.0%   wasted 0 B            │
│update   ████████████  17.5 ms││  ██                                      │
│prefetch ████           7.6 ms││recall      32.4%                         │
│total                  36.6 ms││hits 38/38   covered 948/2926             │
```

Keys: `q` quit, `p` pause the display, `s` save state now, `r` reload config.
`s` and `r` only work with `--tui`; `top` is read-only and says so on screen.

### Reading the numbers

- **plan / fetched / already cached** — how much the planner selected, how much
  of it actually had to come off disk, and how much was in the page cache
  already. A large "already cached" share means the page cache is doing the work
  and preload-ng has little to add right now.
- **unread N/M (K chk)** — memory ran short while the plan was being read, so N
  of its M maps were left unread. preload-ng reads in score order and checks
  the budget again each time it has read 1/16 of what the last check found; K
  is how many checks that took. Shown only when it happens.
- **cand N→M** — how many maps scored above zero, and how many of those made it
  into the plan. If the two are equal while the budget still has room, the
  predictor is what limits the plan, not the memory budget.
- **precision** — of the files preload-ng warmed, how many were then opened.
- **recall** — of the eligible files that were opened, how many had been warmed.
  This is the one that says whether preload-ng is earning its keep.
- **exec** — the same recall over executable formats only. Of the files a
  program merely opens, preload-ng learns only executable formats: native
  binaries and libraries (ELF), Windows binaries run by Wine or Proton and .NET
  assemblies (PE), Java archives (`.jar`) and Electron application archives
  (`.asar`). A document or a log is input, not part of the program, so it is
  never learned and plain recall counts it as a miss. **unlearned** in the model pane counts those opens. A
  large number there means something is reading a lot of files as input — a
  recursive grep, a backup, an indexer — and none of it enters the model.
- **unavailable** in the accuracy pane means file-open events are not being
  observed at all — fanotify needs `CAP_SYS_ADMIN`. It is not the same as 0%,
  so it is shown differently.

### The status socket

`top` reads a Unix socket that the daemon opens at
`/run/preload-ng/status.sock` (as root) or
`$XDG_RUNTIME_DIR/preload-ng/status.sock`. It carries the paths of running
executables, so the daemon chmods the socket 0600 right after binding it, or
0660 for its group when it runs as root with a group other than root (as under
the shipped unit's `Group=preload-ng`; `crates/cli/src/status_server.rs`), and
it sets 0700 only on a directory it
created itself — an existing directory keeps the permissions it has
(`crates/cli/src/status_server.rs:76-87`). Disable it with `status_socket = false`.

Under systemd the directory is pre-created by the unit, so what you measure is the
unit's mode, not the daemon's: on the install these numbers were taken from,
`/run/preload-ng` is `drwxr-x---` 0750 root:preload-ng and the socket is
`srw-rw----` 0660 root:preload-ng, widened to that group by `Group=preload-ng`
and `RuntimeDirectoryMode=0750`. Run `top` as the daemon's user, or as a member of the
group the socket was granted to.

The protocol is newline-delimited JSON, one snapshot per cycle, so anything that
reads lines can consume it:

```bash
sudo socat - UNIX-CONNECT:/run/preload-ng/status.sock | jq .accuracy
```

## Configuration file locations and precedence

If `--config` is provided, that file is used first. If `--config-dir` is also
provided, any `.toml` files in that directory are appended (sorted by name).

If `--config` is not provided, preload-ng searches in this order (later files
override earlier ones):

1. `/etc/preload-ng/config.toml` (if it exists)
2. `/etc/preload-ng/config.d/*.toml` (sorted)
3. `$XDG_CONFIG_HOME/preload-ng/config.toml` (or `$HOME/.config/preload-ng/config.toml`)
4. `./config.toml` (current directory)
5. `--config-dir` (if provided, sorted)

## Runtime controls (signals)

- **SIGHUP**: Reload configuration. The learned model is carried across the
  reload (it is not a restart, and reloading does not empty what was learned).
- **SIGTERM**: Shut down exactly like Ctrl-C. This is what `systemctl stop` and a
  service restart send, and it is what the packaged unit asks for
  (`KillSignal=SIGTERM`); `crates/cli/src/signals.rs:31-45` handles both.
- **SIGUSR1**: Dump current config + state summary to logs.
- **SIGUSR2**: Save state immediately.
- **Ctrl-C**: Shut down (and save if `save_on_shutdown = true`).

## Configuration reference

All values are in seconds unless noted.

### `[model]`

- `cycle`: Length of one observation/prediction cycle. Smaller values react
  faster but can increase CPU usage.
- `use_correlation`: Whether to use correlation between apps in prediction.
- `minsize`: Minimum total mapped bytes to admit an executable.
- `active_window`: Time window for the active-set (limits Markov edges to recent
  executables).
- `half_life`: Optional decay half-life. If set, it overrides `decay`.
- `decay`: Decay factor for exponential smoothing (ignored if `half_life` is set).
- `kind`: Which built-in model predicts: `delta` (default) or `markov`. It is
  also the fallback of a `[system.predictor]` plugin. The models store their
  state under their own names, so switching starts the new one from nothing;
  the other model's rows are moved aside at startup, not read as its own.

`markov` keeps, for every pair of recently active programs, a Markov chain over
whether each of the two is running. `delta` fits one linear map, by least
squares, from the set of programs in use (running, or seen by any source this
cycle) to the programs that come into use next cycle. It keeps how often
programs were in use together and what followed, and each cycle solves for the
map exactly, by keeping a Cholesky factor up to date (about 0.5 ms a cycle for
750 programs; the matrices are dense, about 20 bytes × programs², 11 MB for
750). An estimate is a probability and never climbs towards 1,
and two programs that predict the same thing do not count the same evidence
twice. Until a program has been seen a few times its estimates are held back by
a prior worth one observation. It is linear, so "C follows only when A and B
are both in use" is out of its reach (as it is of the pairwise chains).

### `[model.delta]`

- `memory`: How long evidence lasts, in daemon running time (default 604800,
  7 days). Each cycle the statistics are multiplied by `1 - cycle/memory`, a
  half-life of about 0.69 × `memory`. Nothing fades while the daemon is not
  running. For a program not in use, the evidence for and against what it
  predicts fades together, so its estimate stays and only the confidence drops.
  Once the evidence that a program was used falls below one observation, the
  program leaves the model (`memory × ln n` for a program in use for `n`
  cycles: about a month for 100, two cycles for a program that ran once). This
  is what keeps the hundreds of one-off programs of a build (cargo's
  `build-script-build`) from piling up. `0` never forgets and never drops
  anything, which also stops the model following a change of habit.

### `[model.memory]`

Controls the prefetch budget as a weighted sum of memory stats. Each value is a
percentage clamped to `-100..=100`.

- `memtotal`: Percent of total memory to include in budget. Default `-5`.
- `memavailable`: Percent of available memory to include. Default `100`.

"Available" here is **free** memory: `MemFree` plus half of `SReclaimable`,
less a small reserve (0.5% of RAM, at least 64 MiB). It is not the kernel's
`MemAvailable`, which counts the page cache as available; spending that would
make prefetching evict what is already cached. The defaults therefore read:
fill free memory, but keep 5% of RAM free. When free memory is below 5% of RAM
the budget is zero and nothing is prefetched, which is intended: the memory is
in use, by programs or by cache, and preload does not compete with either.
The budget is computed again for every segment while the plan is read, so it
follows memory taken by other programs meanwhile.

### `[system]`

- `doscan`: Include `/proc` scanning as an observation source. Turning it off
  no longer disables observation altogether — with `fanotify = true` the daemon
  runs on file-open events alone, which is a valid (and much cheaper)
  configuration. With both off there are no sources at all, and the daemon says
  so rather than pretending to work.
- `dopredict`: Enable or disable prediction (planning still runs).
- `autosave`: Default autosave interval (seconds) if persistence is enabled.
- `exeprefix`: Allowed/denied executable prefixes. Use `!/path` to deny; the
  longest matching prefix wins.
- `mapprefix`: Allowed/denied map prefixes (same matching rules as `exeprefix`).
- `prefetch_backend`: Backend name. Built in: `auto`, `readahead`, `madvise`,
  `read`. `auto` picks the fastest one usable on this system. A misspelled or
  unavailable name is reported at startup together with the list of names that
  do work — prefetching is then disabled rather than silently substituted, so
  what you configured is what runs or nothing does.
- `sortstrategy`: `none | path | block | inode` (default `block`). The order in
  which the maps of one **segment** are read. The plan is read in score order,
  one segment at a time, each segment being 1/16 of the memory budget as it
  stands when the segment starts, and never more than `prefetch_segment_mib`; within a segment every map is read before
  memory is looked at again, so reordering it never lets a lower score displace
  a higher one. `block` reads in physical disk order (`FIEMAP`) on a rotating
  disk, falling back to inode order where a filesystem cannot report extents,
  and keeps the score order on a disk without seek cost (SSD, NVMe), where the
  order gains nothing. `inode` and `path` approximate disk order without the
  lookup. Measured on a 2 TB HDD (btrfs), 3,000 files / 578 MiB read cold:
  none 21–23 MiB/s, path 41 MiB/s, inode 46 MiB/s, block 49–50 MiB/s.
- `prefetch_segment_mib`: The most one segment may hold, in MiB (default
  `256`; `0` removes the cap). Memory is looked at again only between
  segments, so with a large budget (right after boot) an uncapped segment
  would be gigabytes: half a minute of reading on a hard disk without checking
  memory once. 256 MiB is about 5 seconds on a disk reading 50 MiB/s and
  0.2 seconds on NVMe. A larger value sorts over more files on a rotating disk
  (see `sortstrategy`) at the price of checking memory less often.
- `prefetch_concurrency`: Number of parallel prefetch workers. The default is
  **1**, and omitting the field keeps that default — it does not mean "use all
  CPU cores". Write a number to go wider. `0` disables prefetch entirely.
  Values above 1 now actually work: until 2026-08-20 the executor discarded all
  but `1/concurrency` of each plan, so anything other than the default of 1
  made prefetching worse.
- `policy_cache_ttl`: Cache admission rejections for this many seconds. `0`
  disables caching.
- `policy_cache_capacity`: Max number of cached rejection entries. `0` disables
  caching.
- `residency_ttl_cycles`: How many cycles to trust a "this map is already
  cached" observation before checking again. Checking costs an
  mmap/mincore/munmap round trip per map, and on a machine with spare memory
  nearly every candidate is already resident, so re-checking all of them every
  cycle can dominate the cycle's cost. The memory of it is dropped early
  whenever available memory falls noticeably, since that is when eviction
  actually happens. `0` re-checks every cycle.
- `status_socket`: Expose runtime status on a Unix socket for `preload-ng top`.

### `[[system.plugin]]`

External observation plugins, run as child processes. They report what programs
are running and what files those use, and preload-ng folds that into the same
model it builds from `/proc` and fanotify.

```toml
[[system.plugin]]
name = "pinned"
command = "/usr/libexec/preload-ng/pinned.py"
args = ["/etc/preload-ng/pinned.list"]
user = "nobody"
```

- `name`: shown in logs and as the source name in `preload-ng top`.
- `command`: absolute path to the program.
- `args`: arguments passed to it.
- `user`: optional. Drop to this user before `exec`. preload-ng runs as root
  with `CAP_SYS_ADMIN`; a plugin that does not need that should not have it. If
  the name cannot be resolved the plugin is not started, rather than running
  with privileges the configuration asked to give up. Switching users needs
  `CAP_SETUID` and `CAP_SETGID`, which the packaged system unit grants; under
  the user service leave `user` out.

A plugin is a peer of the built-in sources, not an addition to them, so running
only a plugin is a valid configuration:

```toml
[system]
doscan = false
fanotify = false
```

A plugin that exits is restarted with backoff; while it is down the daemon keeps
running on whatever other sources it has. `preload-ng top` shows each source
with its own event and drop counts, so a plugin that is failing or sending
rejected data shows up as a number rather than as silence.

### `[system.predictor]`

An external predictor plugin, replacing the built-in model (`model.kind`).
Singular: only one predictor runs.

```toml
[system.predictor]
command = "/usr/libexec/preload-ng/recency.py"
user = "nobody"
timeout_ms = 5000
```

- `timeout_ms`: how long to wait for an answer each cycle. Defaults to a quarter
  of `cycle`. It bounds the predictor's share of the cycle; it is not a target
  for how fast a plugin should be.

When no answer arrives in time the built-in predictor is used for that cycle,
and `preload-ng top` shows the substitution in its header:

```
backend readahead  predictor recency.py->delta (12 fallbacks)
```

Check that before reading benchmark results: numbers gathered while the daemon
was falling back describe the built-in predictor, not the plugin.

Writing one: see [docs/plugin-protocol.md](./docs/plugin-protocol.md). The
protocol is newline-delimited JSON over stdout, so a plugin can be written in
any language; `examples/plugins/pinned.py` is a complete one in about 150 lines
of dependency-free Python.

### `[persistence]`

- `state_path`: Path to the SQLite state DB. Defaults to
  `$XDG_CACHE_HOME/preload-ng/state.db` (`~/.cache/preload-ng/state.db`).
- `autosave_interval`: Optional override for autosave (seconds).
- `save_on_shutdown`: Save state when the process exits cleanly.

## Common recipes

- **Observe only (no I/O):**

  ```bash
  cargo run -p cli -- --no-prefetch
  ```

- **Disable persistence:**

  ```bash
  cargo run -p cli -- --no-persist
  ```

- **Run once (one tick):**

  ```bash
  cargo run -p cli -- --once
  ```

## Operational notes and safety

- **One daemon per state database:** the daemon keeps an advisory `flock` on
  `preload-ng.lock`, in the same directory as the state DB
  (`crates/orchestrator/src/persistence/instance_lock.rs:31-76`), and a second
  instance started against the same database refuses to run and names the pid
  holding the lock. Use a private `--state` (and `--status-socket`) for a second,
  isolated instance.
- **Linux only:** uses `/proc`, `fanotify`, and `readahead(2)`/`madvise(2)`.
- **Prefetching uses disk I/O:** it can increase I/O load on slow disks. Tune
  `prefetch_concurrency` and memory budget to fit your system.
- **Permissions:** prefetch uses `posix_fadvise` on files; lack of permission can
  cause warnings but should not crash the daemon.

## Troubleshooting

- **"no config files found"**: preload-ng falls back to defaults. Add a config
  file and rerun or pass `--config`.
- **No maps admitted**: check `minsize`, `exeprefix`, and `mapprefix` rules.
- **No state DB**: defaults to `~/.cache/preload-ng/state.db`. Override with
  `state_path` or `--state`.
- **`preload-ng top` says "no status socket"**: the daemon is not running, or
  it was started with `status_socket = false`. If it says "permission denied",
  the daemon is running as a different user — run `top` as that user.
- **Accuracy shows "unavailable"**: file-open events are not being observed.
  fanotify needs `CAP_SYS_ADMIN`; run the daemon as root. Without it preload-ng
  still works from `/proc/[pid]/maps`, but it cannot measure its own hit rate.
- **Nothing is being prefetched (`fetched 0 B` every cycle)**: everything the
  planner selected is already in the page cache. On a machine with plenty of
  free memory this is the normal steady state, and it means the page cache is
  already holding what you need.
