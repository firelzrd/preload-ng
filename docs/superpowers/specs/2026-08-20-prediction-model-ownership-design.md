# Gather training, inference and persistence into the prediction model

Date: 2026-08-20
Status: Accepted
Related: `docs/superpowers/specs/2026-08-20-predictor-plugin-design.md`

## Background

After the plugin API (the 4-way split) was finished, someone pointed out: "persistence
and map weights are tied to the data types, so aren't they the prediction model's
responsibility?" On investigation, **the point was correct, and my earlier explanation
was wrong**. This document corrects it.

Earlier I argued: "the Markov edges live in `Stores` because two parties,
`ModelUpdater` and `Predictor`, share them, and state shared by two parties cannot
belong to either." But those two parties are **the training side and the inference
side of one model**. The sharing is a result of the split, not a reason to justify
it. The argument was circular.

## Verified facts

Checked against the current code (`df40eae`).

1. **There is nowhere to put map weights.** `ExeMapIndex` is a bidirectional set of
   `FxHashMap<ExeId, FxHashSet<MapId>>` and cannot hold a value on an edge
   (`stores/exe_map_index.rs:7-10`).
2. **Yet the schema has a weight.** `ExeMapRecord.prob: f32`
   (`persistence/snapshot.rs:51`) is written to SQLite (`repo.rs:157,163`) and
   read back (`repo.rs:274`), but the engine always writes `prob: 1.0`
   (`engine.rs:512`), and the value read back is discarded because `ExeMapIndex`
   cannot hold it. **A column that only round-trips the constant 1.0 and that
   nobody uses.**
3. **`derive_map_scores` disguises a model assumption as a mechanical transform.**
   `map_score = 1 - Π(1 - exe_score)` (`prediction/predictor.rs`) implicitly assumes
   `P(map is needed | exe is needed) = 1.0`. With weights it would be
   `1 - Π(1 - exe_score × edge_prob)`, where `edge_prob` is a learned value.
   **A plugin predictor cannot express per-map weights.**
4. **`DefaultModelUpdater` trains Markov.**
   `prune_inactive` (`:165`), edge creation between active exes (`:167-184`),
   adding `both_running_time` and `edge.update_state(.., self.decay)`
   (`:198-206`). The name is generic but the contents are model-specific.
5. **`ModelDelta.new_edges` is written but never read.** There are no references
   besides its definition (`model_updater.rs:19`) and the `push` (`:181`).
6. There are 13 references to `stores.markov`: 2 inference, 2 training, 1 status,
   1 dump, 5 snapshot, 2 tests. Moving it is a traceable amount of work.

## Goals

- Gather training, inference and persistence into one model, so that swapping the
  model swaps all of them together.
- Make map weights **expressible** (whether to learn them is a separate decision).
- Drive model-specific shapes out of the persistence schema.
- Delete the dead fields (`ExeMapRecord.prob`, `ModelDelta.new_edges`).

## Out of scope

- **Actually learning map weights.** Making them expressible is a structural fix,
  but learning them is a change in prediction behaviour, a separate change that
  should go in only after measuring with `bench accuracy`. The current Markov model
  stays at weight 1.0.
- Improving the prediction algorithm itself.
- Bumping the plugin protocol version. The exe-scores-only contract stays as v1;
  map weights can be added later as a backward-compatible optional field.

## Design

### Reassigning responsibilities

| Kind | Contents | Current location | Moves to |
|---|---|---|---|
| Bookkeeping of observations | which exes / maps exist, exe->map edges, active set | `Stores` | unchanged |
| Model training | Markov edges, (future) map weights | `ModelUpdater` | **model** |
| Model inference | scoring | `Predictor` | **model** |
| Model persistence | `MarkovRecord` | engine + fixed schema | **model** |

### `PredictionModel`

Replaces `Predictor`.

```rust
pub trait PredictionModel: Send {
    /// Learn from observations. What `DefaultModelUpdater` does to markov today.
    fn learn(&mut self, ctx: LearnContext<'_>);

    /// Produce scores.
    ///
    /// Returns both exe and map scores. Map score derivation is not fixed outside the
    /// trait because uniform weighting (`derive_map_scores`) is a model assumption, not
    /// an algorithm-independent transform. A model with weights can use its own formula here.
    fn predict(&mut self, ctx: PredictContext<'_>) -> Prediction;

    /// State to persist. Nothing is saved if there are no rows.
    fn save_state(&self, stores: &Stores) -> ModelState {
        ModelState::default()
    }

    /// Restore from saved state. The implementation checks the name and version.
    fn load_state(&mut self, state: ModelState, stores: &Stores) {}

    /// Name for diagnostics. **Not used as the persistence matching key.**
    fn name(&self) -> &str;

    /// Number of elements held. `None` if it cannot be counted.
    fn size(&self) -> Option<usize>;

    /// State of an out-of-process model. `None` for built-in models.
    fn status(&self) -> Option<PredictorStatus> {
        None
    }
}
```

**Correction 1 (found during implementation)**: The original plan split
`snapshot() -> Vec<ModelRow>` and `snapshot_version()`, with the caller using
`name()` as the storage key. That breaks. An out-of-process model saves **its
fallback's state**, but its `name()` is the name of the implementation actually
running (which changes on fallback), so the built-in model's rows would be written
under the running plugin's name. The name and version must be **declared by
whoever wrote them**, so the whole `ModelState` is passed instead.

**Correction 2 (found during implementation)**: As a reason to split `learn` and
`predict`, I wrote that "the plugin can use the 18-24 ms between the update stage and
the predict stage", but that is wrong. `learn` needs the result of `updater.apply`,
so it can only be placed **after** those 18-24 ms. The actual gap is tiny and no
meaningful pipelining happens.

The real reason to split them is that **learning can continue while
`dopredict = false`**. `learn` is called every tick regardless of configuration, so
while prefetch is stopped the built-in model keeps training and the plugin keeps
receiving ticks. If they were folded into a single `score_exes`, the model would
start going cold the moment prefetch was stopped.

### Persistence

The model decides the **shape** of the rows; the repository only **stores** them.

```rust
/// One row a model persists.
pub struct ModelRow {
    /// Primary key. One for a unary model, two for a model over pairs.
    pub keys: Vec<PathBuf>,
    /// Values. The model decides what the order means.
    pub values: Vec<f32>,
}
```

On the SQLite side, one table.

```sql
CREATE TABLE model_state (
    model_name TEXT NOT NULL,
    version    INTEGER NOT NULL,
    key_a      TEXT NOT NULL,
    key_b      TEXT,           -- NULL for unary models
    values     TEXT NOT NULL,  -- JSON array of numbers
    PRIMARY KEY (model_name, key_a, key_b)
);
```

Decisions:

- **Values are a JSON array of numbers.** The current `markovs` table holds
  `time_to_leave` and `transition_prob` as rkyv BLOBs, so their contents cannot be
  read when opened with `sqlite3`. JSON is not keeping the status quo but an
  **improvement**: the order of values can be checked by eye. For Markov, a row has
  21 numbers (`time_to_leave` 4 + `transition_prob` 16 + `both_running_time` 1),
  and the row count is the same as the current `markovs` table.
- **Numbers are held as f64.** `both_running_time` is a u64 count of seconds, and in
  f32 the step becomes coarser than 1 second past 2^24 seconds (about 194 days of
  model time). In a JSON text representation f64 costs no more, so we choose the
  side that creates no precision cliff.
- **Rows whose `model_name` and `version` do not match are discarded on load.** A
  positionally packed sequence of values is silently misread when the layout
  changes. `PreloadEngine::load` already has a policy of "discarding at startup the
  maps the current `mapprefix` does not allow", and this extends it to the model.
- When rows are discarded, the count is reported with `info!`. Learning is not
  silently restarted.

`markov_edges` disappears from `StateSnapshot`, and so does `ExeMapRecord.prob`.

```rust
pub struct StateSnapshot {
    pub model_time: u64,
    pub last_accounting_time: u64,
    pub exes: Vec<ExeRecord>,
    pub maps: Vec<MapRecord>,
    pub exe_maps: Vec<ExeMapRecord>,   // prob removed
    pub model: ModelState,             // added
}

pub struct ModelState {
    pub name: String,
    pub version: u32,
    pub rows: Vec<ModelRow>,
}
```

### `MarkovModel`

Merges `MarkovPredictor` and the markov part of `DefaultModelUpdater`.
`MarkovGraph` and `EdgeKey` move from `stores/` to `prediction/markov/`.

- `learn` - `prune_inactive`, edge creation between active exes, adding
  `both_running_time`, `update_state`.
- `predict` - the current `score_exes` followed by `derive_map_scores`.
- `snapshot` / `restore` - `keys: [exe_a, exe_b]`, 21 `values`.

`ExeId` is a slotmap key and does not survive restarts, so `restore` looks it up
again from the path with `stores.exes.id_by_key()`. This is the same handling as the
current `stores_from_snapshot`.

### Absorbing the impact

- `Counts::markov_edges` -> `Counts::model_entries` (`model.size()`). Drives a
  specific model's vocabulary out of a generic type.
- Delete `ModelDelta.new_edges` (fact 5).
- `Services.predictor: Box<dyn Predictor + Send>` ->
  `Services.model: Box<dyn PredictionModel + Send>`.
- `PluginPredictor` -> `PluginModel`. In `learn` it trains the fallback and then
  sends the tick; in `predict` it waits for the reply. **Persistence is delegated to
  the fallback** - the plugin's model belongs to another process and its contents
  are not visible, but the fallback's state is worth saving (removing the plugin
  does not leave a cold model).
- Add `period` (the number of seconds of model time this tick accounted for) to
  `ModelDelta`. Since `learn` runs after `updater.apply`, it can no longer be
  recomputed from `last_accounting_time`.
- Add `learn` to `TickTimings`. Learning and inference are measured as separate
  stages.
- `STATUS_SCHEMA_VERSION` to 2. `counts.markov_edges` becomes
  `counts.model_entries: Option<usize>`; both the name and the type change.
- The dependency on rkyv goes away. It had no use other than the BLOBs in the
  `markovs` table.

### Migration

**Correction 3 (verified after implementation)**: I originally wrote "discard
snapshots of a different version and start from empty", but when I actually built a
v1 DB and tried it, **that was not necessary**. The SQL migration drops `markovs` and
removes `exe_maps.prob`, so exes / maps / exe-map edges migrate with their meaning
intact. Only the learned Markov state is lost, and it is rebuilt by running again.

So `SNAPSHOT_SCHEMA_VERSION` goes up to 2, but **a v1 DB can be read**. Discarding
even the observation bookkeeping would only have thrown away what could be migrated.

## Results

All stages were carried out at once (the user's choice).

- Tests 316 -> 327 (all passing), `xtask gate` passes.
- Confirmed on a real machine (non-root, `--no-prefetch`):
  - After saving, the DB has no `markovs`, no `exe_maps.prob`, and `model_state`
    has 4095 rows (`markov` / version 1).
  - A row is readable in `sqlite3`:
    `[0.0,...,0.0,11.0]` (the last one is `both_running_time`).
  - After a restart the state is restored and learning continues
    (`both_running_time` of the same edge goes 11 -> 19).
  - A DB with `model_name` rewritten and a DB with `version` rewritten are both
    discarded with an `info!` that includes the row count.
  - Starting with a plugin (`recency.py`) configured, the plugin answers with 0
    fallbacks, while the saved state is under the `markov` name. Removing the plugin
    and restarting carries that state over (7 -> 15, nothing discarded).

## Stages and verification

| Stage | Contents | Done when |
|---|---|---|
| A | Define the `PredictionModel` trait and `ModelRow`. Gather markov into `MarkovModel` (moved from `Stores`) | The existing 316 tests pass |
| B | Move persistence to the `model_state` table. Delete `prob` and `markov_edges` | Round-trip test. Tests that rows are discarded on name / version mismatch |
| C | `PluginPredictor` -> `PluginModel`. Split into `learn`/`predict` | The existing plugin tests pass |
| D | `Counts::model_entries`, reflect in the TUI, delete dead fields | Rendering tests |
| E | Check on a real machine | `xtask gate`, the daemon can save and restore state |

### Tests

Newly needed:

- A `MarkovModel` `snapshot` -> `restore` round trip preserves the edge values.
- `restore` discards rows with a different `model_name`.
- `restore` discards rows with a different `version`.
- `restore` discards rows for exes not in `Stores` (the ID cannot be looked up from
  the path).
- `learn` produces the same edge state as the current `DefaultModelUpdater` (stage A
  regression).
- `predict` produces the same scores as before the split.

## Open concerns

- **Values depend on position.** The meaning of the order of the 21 values exists
  only inside the model. `version` prevents misreading, but when peeking with
  `sqlite3` you cannot tell which position is what. This is accepted as the trade-off
  for keeping the row count (EAV would mean 21 times as many rows). The current rkyv
  BLOB has the same positional dependence with no version check, so this is a step
  forward, not back.
- **At most two keys.** Fixed to the two columns `key_a` / `key_b`. A model that
  needs three or more keys requires a table migration. For now no shapes other than
  unary (per exe) and pair (exe pair) are expected to be needed, so we take the shape
  that can be queried with `WHERE key_a = '/usr/bin/vim'` over generality.
- **Map weights only become expressible; they are not learned.** To avoid mixing a
  structural fix with a behaviour change. Whether to add learning is decided after
  measuring with `bench accuracy`.
- **Discard the existing state DB.** We judged that explicitly discarding it and
  relearning is simpler and safer than the value of writing a migration.
