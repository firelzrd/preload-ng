# Out-of-process predictor plugin

Date: 2026-08-20
Status: Accepted
Related: `docs/superpowers/specs/2026-08-20-component-boundaries-design.md`

## Context

**#4** of the four-part plugin API split. The last one.

| # | Content | Status |
|---|---|---|
| 1 | Fix the internal boundaries | Done (`a74872f`, `a814cef`) |
| 2 | Static plugins (prefetch registry) | Done (`73ca574`) |
| 3 | Out-of-process plugins (monitoring) | Done (`a32d963`) |
| **4** | **Out-of-process plugins (prediction)** | **This document** |

It reuses the transport that #3 built (child process, NDJSON, stopping by
process group, restart with exponential backoff) as is. #4 adds two things:
the protocol is **bidirectional**, and it **falls back to the built-in
predictor when no response arrives**.

## Verified facts

Checked against the current code (`a32d963`).

1. `Predictor::predict(&self, stores: &Stores) -> Prediction` takes `&Stores`
   (`prediction/predictor.rs:12`). `Stores` is made of slotmaps, `Arc<Path>`,
   `FxHashMap` and an f16 SoA, and **cannot cross a process boundary**. Making a
   plugin means designing a data contract, not exposing a trait.
2. `MarkovPredictor::predict` does two different kinds of work
   (`prediction/predictor.rs:79-163`).
   - Scoring exes (Markov chain + correlation + usage frequency): the prediction proper
   - **Deriving map scores**: it only folds `map_score = 1 - Π(1 - exe_score)`
     over `exe_maps.exes_for_map()` (`:145-162`). It does not depend on the model at all.
3. `ModelDelta` (`observation/model_updater.rs:16-24`) holds
   `new_exes` / `new_maps` / `new_edges` / `running_now` / `stopped_now` /
   `rejected` / `partial_exes`, all expressed as `ExeKey` (= path).
   **What changed in that tick is already expressed by path.**
4. `ModelDelta` is the product of the update stage and is final before the predict stage
   (`engine.rs:150-166`). The engine already has it when it calls predict.
5. The persistence schema `StateSnapshot` (`persistence/snapshot.rs:23-30`) has
   `markov_edges: Vec<MarkovRecord>` as a fixed field, and `MarkovRecord` has
   `time_to_leave: [f32; 4]` / `transition_prob: [[f32; 4]; 4]`, a **shape specific
   to a 4-state Markov chain**. There is no place to put any other model.
6. `PluginSource` (#3) shares the child through `Arc<Mutex<Option<Child>>>` and on
   stop kills the whole process group with `killpg`. It already has restart with
   backoff, forwarding of stderr to the log, and counting of malformed lines. It can
   be reused as the transport layer.

## Goals

- Make the prediction algorithm replaceable without rebuilding the daemon.
- Make replacements comparable under identical conditions with `xtask bench accuracy`.
  **This is the main goal of #4.** The yardstick (the learning curve built in #2)
  already exists, but there was no way to provide something to compare against.
- Keep prefetching even when the plugin crashes.

## Non-goals

- An alternative in-process predictor. The trait already exists, and adding another
  layer before it is decided what goes in is speculative (the same judgement as #1).
- **Having the daemon take on persistence of the predictor model.** As fact 5 shows,
  the schema is Markov-only and has no place for another model. An out-of-process
  predictor saves its own state to its own file. This is not a compromise but the
  right boundary: a model held by a separate process belongs to that process. When a
  second in-process predictor appears, we start the work of separating observations
  and model in the schema (option C from the previous discussion).
- Per-language SDKs for predictor plugins. The protocol is NDJSON, so the standard
  library is enough.

## Design

### Stage A: separate prediction from derivation

Separate the two kinds of work in fact 2. Without this, the plugin contract would
have to carry `MapKey` (path + offset + length).

```rust
pub trait Predictor: Send + Sync {
    /// The probability that each exe will be needed in the next cycle.
    ///
    /// `delta` is what changed in this tick. It is the only input with which an
    /// implementation that cannot read `Stores` (an out-of-process predictor) can
    /// keep its own model, so it is passed separately from the full state.
    /// Implementations that can read `&Stores` may ignore it.
    fn score_exes(&mut self, stores: &Stores, delta: &ModelDelta) -> FxHashMap<ExeId, f16>;

    /// Name for diagnostics, to show the implementation actually running in status.
    fn name(&self) -> &str;
}

/// Derive map scores from exe scores.
///
/// Folds `map_score = 1 - Π(1 - exe_score)` over all exes that use the map.
/// It is a mechanical transformation that does not depend on the prediction
/// algorithm at all, so there is no reason to rewrite it for each predictor
/// implementation. Having plugins return maps too would put `MapKey` on the
/// wire, and the contract would grow sharply.
pub fn derive_map_scores(
    stores: &Stores,
    exe_scores: &FxHashMap<ExeId, f16>,
) -> FxHashMap<MapId, f16>;
```

`&self` changes to `&mut self` because a plugin predictor holds a pipe and
round-trip state. `MarkovPredictor` can stay stateless.

Engine side:

```rust
let exe_scores = self.services.predictor.score_exes(&self.stores, &model_delta);
let prediction = Prediction {
    map_scores: derive_map_scores(&self.stores, &exe_scores),
    exe_scores,
};
```

### Stage B: protocol

The transport is the same as #3. The role differs, so it is distinguished by `role` in `hello`.

```
daemon -> plugin: {"type":"hello","protocol":1,"role":"predictor"}
plugin -> daemon: {"type":"ready","name":"recency","protocol":1}
```

After that, one round trip per tick.

```
daemon -> plugin: {"type":"tick","scan_id":42,"model_time":840,"cycle_secs":20,
                   "running":["/usr/bin/firefox"],
                   "started":["/usr/bin/firefox"],
                   "stopped":["/usr/bin/git"],
                   "new_exes":["/usr/bin/node"]}

plugin -> daemon: {"type":"scores","scan_id":42,
                   "exes":[["/usr/bin/firefox",0.94],["/usr/bin/git",0.11]]}
```

Rules:

- **`scan_id` is matched across the round trip.** Responses that do not match are
  discarded. This prevents prefetching with stale scores when the response to a
  timed-out tick arrives during the next tick.
- **Path-based.** Internal IDs do not cross the boundary. Unknown paths in a response
  are ignored and counted (to show in numbers a plugin that keeps returning exes that
  do not exist).
- **Scores are 0.0..=1.0.** Out-of-range values are not clamped; **only that element
  is discarded**. Clamping would make a broken predictor look healthy.
- **The plugin does not receive an initial sync.** It learns from a cold state through
  accumulated `tick`s. Sending an initial snapshot would put the whole of `Stores`
  (13693 maps measured) on the wire, and a plugin that persists its own state does not
  need it from the second start on.
- We send `running` / `started` / `stopped` / `new_exes` rather than all exes because,
  as fact 3 shows, the delta is already expressed by path, and there is no need to send
  everything every tick. The plugin keeps its own accumulated state.

### Stage C: fallback and visibility

```rust
pub struct PluginPredictor {
    plugin: PluginProcess,          // reuses the #3 transport
    fallback: Box<dyn Predictor>,   // MarkovPredictor by default
    timeout: Duration,
    stats: PredictorStats,
}
```

- If no response arrives within `timeout`, that tick uses `fallback`.
- If the plugin crashes, it is restarted with the same backoff as #3, and `fallback`
  is used in the meantime.
- **The default timeout is 1/4 of the cycle.** For a 20-second cycle, 5 seconds. It is
  an upper bound that keeps the predictor from eating the whole tick budget, not a
  target for the plugin's response time.

**A fallback must always be visible.** Without this, the plugin could be dead with the
built-in Markov running while the user reads the bench numbers believing they are
evaluating their own predictor. Add to `StatusSnapshot`:

```rust
pub struct PredictorStatus {
    /// Name of the predictor specified in the configuration.
    pub configured: String,
    /// Name of the implementation that actually produced the scores in the last tick.
    pub active: String,
    /// Total number of fallbacks.
    pub fallbacks: u64,
    /// Total number of timeouts.
    pub timeouts: u64,
    /// Total number of unknown paths returned by the plugin.
    pub unknown_paths: u64,
}
```

Show it in the TUI header in the form `predictor markov` /
`predictor lstm->markov (12 fallbacks)`. Highlight it when `configured != active`.

Include it in the `xtask bench accuracy` results too, so that numbers from a run in
which fallbacks occurred are not read as "the plugin's accuracy".

### Configuration

```toml
[system.predictor]
command = "/usr/libexec/preload-ng/recency.py"
args = []
user = "nobody"
timeout_ms = 5000        # cycle/4 when omitted
```

Unlike `[[system.plugin]]` (an array), it is singular. Only one predictor can be chosen.

### Reference implementation

`examples/plugins/recency.py`: an LRU-like predictor based on "what was used most
recently will be used next". It is simpler than Markov and is a **lower bound that is
meaningful as a baseline**. If Markov cannot beat it, there is no justification for
keeping the Markov chain.

## Stages and verification

| Stage | Done when |
|---|---|
| A | Split into `score_exes` / `derive_map_scores`. The existing 293 tests pass, and unit tests for `derive_map_scores` are added |
| B | Unit tests for the protocol (matching, out of range, unknown paths, version mismatch) |
| C | Unit tests for fallback (timeout, plugin death, delayed response) and reflection in status |
| D | Run `recency.py` on a real machine and compare it with Markov using `bench accuracy` |

### Tests

New tests needed:

- `derive_map_scores` produces the same map scores as `predict` before the split
  (regression for stage A). The existing proptest (`predictor_scores_are_bounded`)
  still passes.
- Responses with a non-matching `scan_id` are discarded. **The response to a timed-out
  tick does not leak into the next tick.**
- An out-of-range score discards only that element, and the others go through.
- On timeout, the fallback's scores are used and `fallbacks` increases.
- Ticks keep running while the plugin is dead.
- `configured != active` appears in status.

## Open concerns

- **The synchronous round trip blocks the tick.** `predict` is synchronous, so waiting
  for the plugin's response adds directly to the tick's duration. A 5-second timeout
  against a 20-second cycle is acceptable, but it must be confirmed by measurement via
  `TickTimings.predict`. Going asynchronous (using the previous tick's response in the
  next tick) introduces one cycle of lag, so we do not adopt it until measurements show
  a problem.
- **A plugin returning false scores cannot be prevented.** Returning 1.0 for every exe
  can exhaust the budget. The planner's budget cap is the final safeguard, but the
  accuracy metrics become meaningless. This is a matter of trust, not something to
  prevent technically (the operator decides to install the plugin). `unknown_paths` and
  `fallbacks` help detect malfunctions but do nothing against malice.
- **If `recency.py` beats Markov.** The reference implementation may beat the main
  one. In that case it becomes material for questioning why the Markov chain is kept,
  and we accept that as an outcome of #4 too.
