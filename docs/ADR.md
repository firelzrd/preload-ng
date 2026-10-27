# ADR-0001: PreloadEngine Domain Model and Orchestration

Date: 2026-01-30
Status: Accepted

## Context

The current kernel implementation mirrors the original preload design but uses
self-referential Arc/Weak graphs (Exe <-> Markov). This complicates ownership,
locking, and testing. We want a Rust-centric, SOLID-friendly redesign with a
clear domain language, explicit responsibilities, and a small API surface that
is easy to evolve.

The design should remain faithful to the thesis model (Exe, Map, Markov,
MemStat, State) while removing cross-owned graphs and keeping the system
understandable.

## Decision

We will redesign the core as a data-first domain model with ID-based relations,
and an orchestrator named `PreloadEngine` that wires small services together.

### Domain vocabulary

- Exe: a trackable executable identified by absolute path (ExeKey).
- MapSegment: (path, offset, length) from /proc maps (MapKey).
- MarkovEdge: a 4-state Markov chain for an Exe pair (A,B) keyed by ExeId.
- Observation: a first-class event stream for a single scan cycle.
- Prediction: exe and map scores for the next cycle.
- PrefetchPlan: ordered maps within a memory budget.

### Observation (event stream)

Observation is the output of scanning. It is an ordered stream of events:

- ObsBegin { time, scan_id }
- ExeSeen { path, pid }
- MapSeen { exe_path, map }
- MemStat { mem }
- ObsEnd { time, scan_id, warnings }

Contract:

- Paths are sanitized (no deleted/prelink noise).
- Only file-backed maps are emitted.
- ExeSeen occurs before MapSeen for that exe within a scan.
- Best-effort completeness is allowed (processes may die mid-scan).

### AdmissionPolicy

AdmissionPolicy decides whether a seen exe becomes tracked. It is the only place
that enforces filters (min size, exeprefix, mapprefix). Rejections are kept in a
policy cache (TTL/LRU), not in core model state.

Partial map lists are admissible once size >= minsize, marked as Partial for
future refresh.

### Stores and invariants

We keep data in simple stores and indices:

- ExeStore: ExeId -> Exe, ExeKey(path) -> ExeId
- MapStore: MapId -> MapSegment, MapKey(path, offset, length) -> MapId
- ExeMapIndex: ExeId <-> MapId sets
- MarkovGraph: EdgeKey(ExeId, ExeId) -> MarkovEdge

Invariants:

- ExeKey and MapKey are unique.
- ExeMapIndex has no dangling ids.
- MarkovGraph has no self-edges and at most one edge per pair.

Markov edges are created eagerly for all exe pairs to match the thesis model.

### Active-Set Contract Changes

- ModelUpdater maintains an ActiveSet of recently seen exes (configurable window).
- MarkovGraph edges exist only among ActiveSet pairs; edges are pruned when an exe ages out.
- Predictor treats missing edges as neutral evidence (no contribution).
- Persistence stores only existing edges; ActiveSet is runtime-only.


### Predictor and PrefetchPlanner

Predictor computes exe start probabilities from Markov edges and derives map
scores from the exes that map them. PrefetchPlanner sorts maps by score and
selects within a memory budget computed from MemStat and configuration.
Sort strategies apply only as score tie-breakers, and missing metadata falls
back to score-only ordering.

### Orchestrator

`PreloadEngine` owns stores and services. It exposes:

- tick(): one scan/update/predict/plan/prefetch step, no sleeping
- run_until(cancel_token, control_rx): loop with scheduling, autosave, and control events
- save(): persist snapshot

### Persistence

We persist full snapshots by keys (not internal ids). Snapshot contents:

- model_time, last_accounting_time
- exes (path, time stats)
- maps (path, offset, length, update_time)
- exe_maps (exe_path, map_key, prob)
- markov_edges (exe_a, exe_b, time_to_leave, weight, time)

Runtime/derived data (running set, predictions, memstat) is not persisted.

Autosave is time-based (Duration) and happens at end of tick in run_until.

## Consequences

Pros:

- No self-referential graphs; ownership and locking are simpler.
- Clear separation of responsibilities and testable components.
- Stable domain vocabulary that can expand (e.g., per-user profiles).
- Persistence decoupled from internal IDs.

Cons:

- Slightly more plumbing (IDs + indices).
- Snapshot writes may be heavier than deltas (acceptable for v1).

## Alternatives Considered

- Keep Arc/Weak graphs: rejected due to complexity and deadlocks.
- Delta-only persistence: rejected for v1 due to complexity and replay risks.
- Snapshot-only API (no tick): rejected for loss of testability.

## References

- Behdad Esfahbod, "Preload — An Adaptive Prefetching Daemon", 2006.
- Existing preload-ng kernel implementation (current workspace).

## Addendum: Markov Edge Strategy (Active-Set Lazy)

We will not maintain Markov edges for all exe pairs. Instead, the model keeps
edges only among "active" exes (recently observed within a configurable time
window). Missing edges are treated as neutral evidence (no contribution) during
prediction.

Rationale:

- Reduces CPU/memory from O(N^2) to O(R^2) where R is active exes.
- Preserves prediction quality for the working set of applications.
- Avoids global recomputation for rarely used apps.

Implications:

- ModelUpdater maintains the active set and ensures edges among active exes.
- Predictor treats missing edges as "no signal" rather than zero or negative.
- Persistence stores only existing edges; reactivated exes may rebuild edges.

## Addendum: The Prediction Model Owns Training, Inference, and Persistence

Superseded above: "Stores ... MarkovGraph", "exe_maps (exe_path, map_key, prob)",
"markov_edges (exe_a, exe_b, ...)", and the split of training into ModelUpdater
with inference in Predictor.

The original layout put the Markov graph in `Stores`, its training in
`ModelUpdater`, its inference in `Predictor`, and its persistence in a
Markov-shaped SQL table. That was defensible while Markov was the only model.
Once prediction became pluggable it stopped being defensible: swapping the model
meant editing four places to agree, and a plugin had no way to persist anything
because the schema had no shape for it.

Decision: one `PredictionModel` trait owns `learn`, `predict`, `save_state`, and
`load_state`. `Stores` keeps only observation bookkeeping — what exists, what
uses what, what is running.

Persistence becomes one model-agnostic table:

    model_state (model_name, version, key_a, key_b, values_json)

The model decides the shape of a row and names itself; the repository only
stores rows. Values are a JSON array of numbers rather than a blob, so the
database stays readable with `sqlite3` — the previous `markovs` table held rkyv
blobs that could not be inspected at all.

Implications:

- Rows whose `model_name` or `version` does not match the configured model are
  **discarded at load**, with the count logged. Values carry meaning by
  position, so reading another model's rows would silently produce wrong
  numbers rather than fail.
- `exe_maps.prob` is gone. It was always written as 1.0 and always discarded on
  read, because `ExeMapIndex` cannot hold a value on an edge. Map weights are a
  model's business; a model that learns them expresses them in `model_state`.
- `derive_map_scores` is the *default* map derivation, not a model-independent
  transform. `map = 1 - Π(1 - exe)` assumes every edge has weight 1. A model
  with learned weights overrides it inside `predict`.
- `learn` runs every tick regardless of `dopredict`; only `predict` is gated, by `dopredict` and by the prefetch budget (with no room the plan is empty whatever the scores, so `predict` and `plan` are skipped).
  Turning prefetch off should not cool the model.
- Keys are limited to two columns. A row with three keys is refused rather than
  truncated, since truncation would collide distinct rows on the primary key.
- `SNAPSHOT_SCHEMA_VERSION` is 2. A version 1 database **is** still read: the
  SQL migration drops `markovs` and `exe_maps.prob`, and exes, maps, and
  exe-map edges carry over unchanged. Only the learned Markov state is lost,
  and the daemon relearns it. (An earlier draft of this addendum said version 1
  databases are not read. That was written before the migration was tested;
  it is wrong, and discarding the observation bookkeeping would have been
  strictly worse than migrating it.)


## Addendum: Retention — the Model Must Also Forget

Superseded above: "Persistence stores only existing edges" implied a bounded
model. It was not bounded.

Nothing was ever dropped for going stale. `ExeStore` had no `remove` at all;
`MapStore::remove` fired only when a file vanished from disk or `mapprefix`
newly forbade it; `ExeMapIndex::remove_exe` was dead code. Only Markov edges
were pruned, via the active set. Measured directly: five throwaway binaries
observed once kept their 5 exes and 85 exe-map edges after their processes
exited and the active window passed, while their 490 Markov edges were pruned.

The consequence is not just memory. `MarkovModel::score_exes` floors every
non-running exe at `1e-6`, so a map stays a prefetch candidate for as long as
any exe that ever mapped it stays in the model — including exes that have not
run in months.

(An earlier draft of this paragraph cited "5521 of 5521 maps" as the candidate
count. That figure was `map_scores.len()`, which has an entry for every map
including the zero-scored ones, not the number scoring above zero. Maps used
only by *currently running* exes score exactly 0, because a running exe scores
0 — it is already in memory. Measured on a young model: 632 of 4613 maps scored
above zero, and all 632 were planned.)

Decision: `model.retention` (default 30 days of model time, `0` disables).
Exes not seen within the window are dropped with their edges; maps not seen
within the window, or left with no exe referencing them, are dropped too.
Exes in the active set are never dropped, so a retention shorter than
`active_window` cannot evict something that is running.

This required fixing a prerequisite bug: `MapSegment.update_time` was set once
and never refreshed, because `MapStore::ensure_with_flag` returned early for an
existing key. Despite the name it held the *first*-seen time, so maps had no
recency signal at all. Without that fix, retention deletes shared libraries
that are still in use — the regression test for it fails in exactly that way.

Implications:

- Retention is **entity-level**, not edge-level. If exe E once mapped file M
  and some other exe keeps M fresh, the (E, M) edge survives regardless of
  whether E still uses M. Decaying that edge is the prediction model's job,
  not the bookkeeping's.
- `ExeId` is a versioned slotmap key, so a removed id resolves to `None` even
  after its slot is reused. Markov edges naming a removed exe score neutrally
  and are pruned by the active set.
- The sweep is O(exes + maps) per tick. Measured at 95 exes and 5229 maps in a
  debug build, the update stage was 61.9 ms with retention off and 57.5 ms with
  it on — within noise.
- `counts.gone_exes` / `counts.gone_maps` report each tick's evictions, and a
  non-zero sweep logs at `info!`. A model that never reports evictions is a
  model that is still only growing.


## Addendum: An Observation Source Says What It Can See, Not What It Means

`ObservationEvent::MapSeen` has carried an `origin` since fanotify was added,
because "this file is mapped" (`proc_maps`) and "this file was just opened"
(`file_open`) are different claims and only the latter can confirm a prefetch
hit. `ExeSeen` had no such field, and every one of them set
`Exe::running = true`.

That was wrong for fanotify. Its `ExeSeen` means "this executable opened a file
during the observation window" — the process may already be gone; `git
--version` lives about five milliseconds. A running executable scores zero, on
the assumption that a live process implies its files are in memory, so marking
short-lived programs as running meant they were **never prefetched** — and
short-lived, frequently launched programs are precisely what preload exists to
accelerate.

Decision: `ExeSeen` carries an `origin` like `MapSeen`. Only `proc_maps` sets
the running flag, because only `/proc` observes existence. Both origins feed
the active set, whose question — "was this used recently?" — both can answer.
Plugins keep the origin they declared in `ready`, so a plugin claiming
`proc_maps` is claiming its observations are of live processes.

Measured with `cargo xtask bench accuracy`: settled recall 38.1% → 63-67% over
two runs, precision unchanged at 100%, candidates per round 24-25 → 42-45,
tick time unchanged at ~20 ms.

Implication worth noting: with `doscan = false` and fanotify as the only
source, nothing is ever marked running, so the Markov chain sees every pair in
the `Neither` state and learns no transitions. Scoring falls back to the
usage-frequency floor, and the residency check does the real filtering. That
configuration was always degraded — fanotify genuinely cannot report what is
running — but this makes the degradation total rather than partial, and it is
better to be honestly blind than confidently wrong.


## Addendum: Why a Running Executable Still Scores Zero (Measured, Rejected)

After `ExeSeen` learned to carry an origin, settled recall reached 63-67% with
precision at 100%. The files still not being warmed were checked by name via
`AccuracyView::top_uncovered`, and they had a clear shape: `libdl.so.2` and
`libpthread.so.0` (14 KB and 21 KB glibc stubs, shared by 13 executables), and
the `pyenv` shim scripts — all opened by `/usr/bin/bash`, which is always
running. A running executable scores zero, so its maps are never candidates.

The obvious move is to drop that rule and let the `mincore` residency check do
the filtering, since it answers the question precisely rather than by proxy.
That was tried and measured:

|                  | rule kept        | rule dropped |
|------------------|------------------|--------------|
| settled recall   | 63.8% / 67.2%    | 88.7%        |
| precision        | 100%             | **5.8%**     |
| candidates/round | 42-45            | 6041         |
| tick time        | ~20 ms           | 33-125 ms    |
| maps prefetched  | 171              | 11681        |

Rejected. 11681 maps warmed to serve 673 opens is 94% waste, and the candidate
set has to be scored and sorted every tick — the cost `ResidencyCache` was
introduced to remove comes straight back.

The rule stands, and the residual gap is understood rather than fixed:

- **A file opened for the first time cannot be predicted.** Over a 12-round
  benchmark this alone caps recall near 11/12.
- **Files opened by an always-running program are unreachable.** This is where
  the remaining named misses live.

A targeted version of the rejected change would help the second case without
the first case's cost: for a *running* executable, maps observed via
`proc_maps` really are resident (the process has them mapped), but maps
observed via `file_open` are not — the process read them at some point and they
may have been evicted since. Scoring only the `file_open` edges of running
executables would reach the pyenv shims without dragging in every mapped page
of every running process.

Not built. It requires a per-edge origin in `ExeMapIndex` and breaks the clean
`exe score -> map score` factorisation, because one executable would then need
two scores depending on the edge. The named misses account for roughly a fifth
of the remaining gap, so the estimated payoff is single-digit recall for a
structural change to the model's core. Recorded here so the trade-off does not
have to be rediscovered.

## Addendum: Learn Code From Opens, Not Input

Every file fanotify saw opened used to become a map of the opening executable.
On the development machine a recursive `grep` over `$HOME` put 5,973,925 files
into the model as maps of `/usr/bin/grep` in about an hour (up to 249,497 in a
single cycle). With 6.04M maps a tick took 2.08 s (predict 1.39 s, update
0.48 s), the daemon held 2.1 GB resident, the database reached 3.4 GB plus a
2.3 GB WAL, and each autosave spent 30 s on one `DELETE`. Retention would have
kept all of it for 30 days.

The tempting fixes were thresholds: treat an executable that opens more than N
files in a cycle as a scanner, or cap the maps per executable. Both need a
number that is not derived from anything, and the per-cycle maxima of ordinary
programs (dpkg 3,305, python 2,424, rustc 2,003, brave 1,688) leave no
principled place to put it. Requiring a file to be seen in two consecutive runs
removes the number but not the problem.

The scanner was not the cause; the rule was. A program reads two kinds of
files: its own code and resources, which are the same every run, and input,
which depends on its arguments. Only the first is predictable from the
executable. Excluding grep, opened-file maps were 8,193 ELF files (15.6 GiB)
against 52,568 others (111 GiB, more than three times RAM): logs, source files,
dpkg lists, Python modules, JSON.

Decision:

- **Mapped files are learned whatever their type.** A mapping is a resource the
  program chose (fonts, icon caches, `locale-archive`), and the address space
  bounds how many there can be.
- **Opened files are learned only if they are an executable format**, judged
  by the mark the loader itself uses:

  | Format | Loader | Mark |
  |---|---|---|
  | ELF | kernel, `ld.so` | magic `\x7fELF` |
  | MZ (PE and DOS) | Wine/Proton, .NET | magic `MZ` |
  | `.jar` | JVM, which picks its class path by name | extension |
  | `.asar` | Electron, which looks for `resources/app.asar` | extension |

  fanotify is needed for all of these. A short-lived program's libraries are
  invisible to a 20-second `/proc` scan; the JVM and Electron read their
  archives rather than map them; and Wine maps only the first 4 KiB of a PE
  whose sections are not page-aligned (most third-party applications and
  games) and reads the rest into anonymous memory. Measured: Wine's own DLLs
  were mapped whole (70 of 75 files), while a 2 MB `MediaCoder.exe` showed a
  single 4096-byte mapping. Under an ELF-only rule a Proton game's code would
  never be learned. The magic is read from the descriptor fanotify hands over,
  so it inspects the opened object itself, costs no extra open, and hits the
  page cache. `.jar` is judged by name because its ZIP magic is shared with
  `.docx` and `.epub`.

  Not included: `.py`, `.pyc`, `.js`, `.class`. Their loaders also choose by
  name, but they are mostly read by a shared interpreter according to its
  arguments, which the executable does not predict (`python3.10` alone had
  19,289 maps). A shared JVM (`/usr/bin/java`) has the same weakness for
  `.jar`; most Java applications bundle their own runtime (JDownloader's is
  `~/.local/opt/jd2/jre/bin/java`), and every Electron application does, so
  there the executable identifies the application.
- fanotify still reports every open for the accuracy metric. `recall` keeps its
  definition; `recall_executable` restricts the denominator to opens of
  executable formats so the model's own range can be compared across
  versions.

Cost: resources a program reads with `read()` rather than mapping (individual
PNG/SVG icons, theme CSS, config files, game assets) are no longer prefetched.
A scanner that reads executables as input (a recursive grep over build
directories) still teaches the model those files: about 0.3% of grep's 5.97M
were ELF. That is bounded by the number of executables on disk, not by the
number of files.
