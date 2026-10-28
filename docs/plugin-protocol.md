# Plugin protocol

preload-ng can take observations *and predictions* from external processes.
An observation plugin reports what programs are running and what files they
use, which preload-ng folds into the same model it builds from `/proc` and
fanotify. A predictor plugin replaces the built-in model (`model.kind`) entirely.

Plugins are ordinary programs in any language. They run as child processes of
the daemon and speak newline-delimited JSON.

There are two roles, distinguished by the `role` field of the `hello` line:

| Role | Direction | Configured as |
|---|---|---|
| `observation_source` | plugin to daemon, streaming | `[[system.plugin]]` (many) |
| `predictor` | request and response, once per cycle | `[system.predictor]` (one) |

Everything below the horizontal rule covers the predictor role; the rest
describes observation sources.

## Why out of process

preload-ng runs as root with `CAP_SYS_ADMIN` — it needs that for fanotify.
Loading third-party code into that process would give it the same privileges,
and Rust has no stable ABI, so a compiled plugin would break on every toolchain
bump. A child process avoids both: the daemon can drop privileges before `exec`,
a crashing plugin cannot take the daemon down, and the plugin can be written in
whatever language suits the job — eBPF tooling in C or Go, an experiment in
Python.

## Lifecycle

The daemon starts the plugin, writes one `hello` line to its stdin, and reads
messages from its stdout until the process exits. Anything on stderr is
forwarded to the daemon's log.

```
daemon                                    plugin
  |-- spawn (optionally as another user) ---->|
  |-- {"type":"hello",...} on stdin --------->|
  |<------------- {"type":"ready",...} -------|
  |<------------- {"type":"exe_seen",...} ----|
  |<------------- {"type":"map_seen",...} ----|
  |                     ...                   |
```

A plugin that exits is restarted with exponential backoff (1s doubling to a
60s ceiling). While it is down the daemon keeps running on its other sources;
losing one observation source shrinks what is seen, it does not stop
prefetching.

On shutdown the daemon kills the plugin's whole **process group**. A plugin that
spawns helpers should expect them to be killed too — and must not rely on
outliving the daemon.

## Messages

One JSON object per line. A `type` the daemon does not know fails to parse, and
a failed parse is **counted, not fatal**: the source's `events_dropped` counter
goes up by one and the daemon keeps reading
(`crates/orchestrator/src/observation/plugin/source.rs:446-453`). Predictor
lines are handled the same way
(`crates/orchestrator/src/prediction/plugin/model.rs:614-622`). Drop counts are
reported per source in `preload-ng top` and in the status snapshot, so a plugin
that sends a future message type shows up as a number while the events it does
speak keep flowing.

A line is at most **64 KiB** for an observation plugin and **4 MiB** for a
predictor (whose `scores` carry one element per program). A longer line, or one
that is not valid UTF-8, is discarded and counted like an unparseable one;
reading continues with the next line. The limit exists so that a plugin writing
without newlines cannot grow the daemon's memory. stderr lines over 64 KiB
(4 MiB for a predictor) are replaced in the log by a note that one was dropped.

The handshake version is the part that really is a protocol error. A `ready`
naming a protocol the daemon does not speak closes the connection, and the
plugin is restarted with backoff
(`crates/orchestrator/src/observation/plugin/source.rs:462-468`); a predictor
that speaks the wrong version, sends anything before `ready`, or never becomes
ready fails to start
(`crates/orchestrator/src/prediction/plugin/model.rs:628-648`).
Starting is retried after 1, 2, 4, … cycles, at most 32 cycles apart, because
waiting for `ready` happens inside the cycle; a successful start resets the
interval, so a predictor that crashes while running is restarted on the next
cycle. A version
mismatch is therefore reported, and an unrecognised message type is not
half-understood — it is drops you can count.

### hello (daemon to plugin)

```json
{"type":"hello","protocol":1,"role":"observation_source"}
```

Sent once, then stdin is closed. A plugin may ignore it, but should check
`protocol` and exit non-zero if it does not recognise the version.

### ready (plugin to daemon)

```json
{"type":"ready","name":"ebpf-exec","protocol":1,"origin":"file_open"}
```

Send this once, before any events. `protocol` must be `1`; anything else makes
the daemon reject the plugin and restart it. `name` is for diagnostics. Events
sent before `ready` are dropped, since their origin is not known yet; they are
counted in `events_dropped` and in the `events_before_ready` detail.

`origin` declares what kind of observation this plugin makes, and applies to
every event it sends. **There is no default, deliberately.**

| `origin` | Meaning | Effect |
|---|---|---|
| `file_open` | "this file was just opened" | Only executable formats are learned (ELF and PE/DOS by their magic, `.jar` and `.asar` by name; the daemon checks); every open counts towards preload-ng's own hit-rate measurement |
| `proc_maps` | "this file is currently mapped" | Feeds the model whatever the file type; not used to confirm a hit |

Declaring `file_open` when you are not observing opens silently inflates the
precision preload-ng reports about itself. If you are reporting a standing set
of files rather than observed opens, say `proc_maps`.

Opened files that are not an executable format are not learned, because what a program opens
besides its own code is mostly input — what it was asked to read — and cannot
be predicted from the program. Mapped files are a program's own resources and
are learned regardless of type.

### exe_seen (plugin to daemon)

```json
{"type":"exe_seen","path":"/usr/bin/firefox","pid":4242}
```

`path` must be absolute. `pid` only distinguishes processes within one cycle;
use `0` if the observation is not tied to a live process.

### map_seen (plugin to daemon)

```json
{"type":"map_seen","exe":"/usr/bin/firefox","path":"/lib/libxul.so","size":198000000}
```

`exe` and `path` must both be absolute. `size` is optional: omit it and the
daemon calls `stat` itself, which costs a syscall per event, so send it if you
already know it.

### warning (plugin to daemon)

```json
{"type":"warning","message":"ring buffer overflow, 412 events lost"}
```

Logged at warning level under the plugin's name and counted in the source's
`warnings` detail. Up to 64 are logged per cycle; the rest are counted as
`warnings_dropped` and not logged. Use it for the plugin's own gaps — a dropped event is a hole in what preload-ng can measure,
and it should be visible rather than silent.

## What the daemon checks

The plugin is not a trusted input. Before an event reaches the model:

- Relative paths are rejected. They cannot be resolved later, so a prefetch
  would fail on every cycle.
- Paths containing `(deleted)` are rejected, matching the rule applied to
  `/proc/[pid]/maps`.
- Zero-length files are dropped; there is nothing to warm.
- Unparseable lines are counted and skipped. One bad line does not end the
  stream.
- Events sent before `ready` are dropped and counted.
- At most 64 warnings are taken per cycle. The rest are counted as
  `warnings_dropped` in the source's details.

Rejected messages are counted in the plugin's `events_dropped`, visible in
`preload-ng top`, so a plugin sending relative paths shows up as a number
rather than as silence.

Filtering by path prefix or minimum size is **not** done here. That is the
admission policy's job (`exeprefix`, `mapprefix`, `minsize`) and applies to
plugin events exactly as it does to built-in ones.

## Configuration

```toml
[[system.plugin]]
name = "pinned"
command = "/usr/libexec/preload-ng/pinned.py"
args = ["/etc/preload-ng/pinned.list"]
user = "nobody"
```

- `name` — shown in logs and in `preload-ng top` as the source name.
- `command` — absolute path.
- `user` — optional. Drops to that user before `exec`. If the name cannot be
  resolved the plugin is **not started**: running it as root anyway would be the
  opposite of what the setting asks for. Dropping needs `CAP_SETUID` and
  `CAP_SETGID`; the packaged system unit grants both. A user service cannot
  switch users, so leave `user` out there: the plugin already runs as you.

Plugins are peers of the built-in sources, so this is a valid configuration:

```toml
[system]
doscan = false      # no /proc scanning
fanotify = false    # no open monitoring
```

with a plugin as the only source of observations.

## Example

`examples/plugins/pinned.py` keeps a fixed list of programs warm regardless of
what the model predicts. It is ~150 lines of Python with no dependencies, and
shows the whole protocol: reading `hello`, sending `ready` with an honest
`origin`, resolving shared libraries, and emitting events.

## Testing a plugin by hand

The protocol is plain text, so a plugin can be driven from a shell:

```bash
echo '{"type":"hello","protocol":1,"role":"observation_source"}' | ./my-plugin
```

Anything it prints is what the daemon would see.


---

# Predictor role

A predictor plugin answers one question per cycle: for each program, how likely
is it to be needed next? The daemon turns those exe scores into map scores
itself, so a plugin never deals with file offsets or lengths.

## Lifecycle

```
daemon                                       plugin
  |-- spawn (optionally as another user) ------->|
  |-- {"type":"hello",...,"role":"predictor"} -->|
  |<---------------- {"type":"ready",...} -------|
  |                                              |
  |  per cycle:                                  |
  |-- {"type":"tick","scan_id":42,...} --------->|
  |<-- {"type":"scores","scan_id":42,...} -------|
```

**No answer within the timeout means the built-in predictor is used for that
cycle.** Being slow is not an error, but the daemon counts it and shows it, so a
plugin that never answers cannot be mistaken for one that is working.

The tick is sent at the start of the daemon's learn stage and the answer is
collected at its predict stage, so a plugin has the gap between the two to work
in. Ticks are sent **even when prefetching is disabled** (`dopredict = false`) --
the tick is learning material, and withholding it would leave a gap in the
plugin's model. The daemon does not collect an answer for those cycles, and
does not count the uncollected answer as stale.

**Keep reading stdin.** The daemon never waits on a write: a tick that does not
fit in the pipe is carried over and pushed in while the daemon waits for the
answer. But a plugin that reads **nothing** for a whole cycle while a tick is
waiting for it is taken to have stopped listening; it is killed and restarted,
and `stalls` goes up by one. A plugin that is merely behind — still reading the
previous tick — has the next tick skipped rather than queued.

## Messages

### tick (daemon to plugin)

```json
{"type":"tick","scan_id":42,"model_time":840,"cycle_secs":20,
 "running":["/usr/bin/vim"],"started":["/usr/bin/vim"],
 "stopped":["/usr/bin/git"],"new_exes":["/usr/bin/node"],
 "seen":["/usr/bin/vim","/usr/bin/git"]}
```

- `scan_id` -- echo this back. See below.
- `model_time` -- the model's clock in seconds. Advances by `cycle_secs` per
  tick, not by wall clock, so a daemon that was stopped overnight resumes where
  it left off.
- `running` -- everything running right now.
- `started` / `stopped` / `new_exes` -- what changed this cycle.
- `seen` -- every program any source observed this cycle, running or not.
  `running` and `started` come from `/proc` alone, so a program fanotify saw
  for a few milliseconds (`git --version`) appears only here. Use
  `running` + `seen` as "in use". Added after the first release of the
  protocol: older daemons omit it, so treat a missing `seen` as empty. Ignore
  fields you do not know; more may be added the same way.

Only the delta is sent. The full model is far too large to ship every cycle
(13693 mapped files on the machine this was developed on), so a plugin
accumulates its own view from the stream.

### scores (plugin to daemon)

```json
{"type":"scores","scan_id":42,"exes":[["/usr/bin/vim",0.94],["/usr/bin/git",0.11]]}
```

- **`scan_id` must match the tick being answered.** A response carrying any
  other value is discarded and counted. Without this, an answer that arrived
  after its timeout would be applied to the following cycle, prefetching for a
  moment that has already passed.
- Scores are 0.0 to 1.0. Out-of-range values are **dropped element-wise, not
  clamped** -- clamping would make a broken predictor look like a working one,
  and the point of this interface is to compare predictors honestly.
- Paths must be absolute. Paths the daemon has never observed are counted and
  ignored; a plugin cannot introduce programs the daemon does not know about.
- An empty list is a valid answer meaning "nothing to predict this cycle", and
  is distinct from not answering at all.

### warning (plugin to daemon)

Same as for observation sources; forwarded to the daemon's log.

## Configuration

```toml
[system.predictor]
command = "/usr/libexec/preload-ng/recency.py"
args = []
user = "nobody"
timeout_ms = 5000
```

Singular, unlike `[[system.plugin]]`: only one predictor runs.

`timeout_ms` defaults to a quarter of `cycle`. It bounds how much of the cycle
the predictor may consume; it is not a target for how fast a plugin should be.

## Seeing whether it is working

`preload-ng top` shows the predictor in the header:

```
backend readahead  predictor recency.py                          <- plugin is answering
backend readahead  predictor recency.py->delta (12 fallbacks)    <- substituted
```

The status snapshot carries the same under `predictor`, along with counts of
timeouts, stale responses, rejected scores, unknown paths, and stalls (plugins
killed for not reading their input). Check these
before drawing conclusions from `cargo xtask bench accuracy`: numbers gathered
while the daemon was falling back describe the built-in predictor, not yours.

## State

A predictor plugin keeps its own model and persists it itself. preload-ng does
not save plugin state: a model held by another process is that process's own
business, and the daemon cannot see inside it. A plugin starts cold on each
daemon start unless it writes its own file.

What the daemon *does* persist while a plugin is configured is the **built-in
fallback's** state, under the fallback's own name. So removing the plugin from
the config leaves a warm built-in model rather than an empty one.

The daemon's own model state lives in a model-agnostic table:

```sql
SELECT model_name, version, key_a, key_b, values_json FROM model_state;
```

Rows whose `model_name` or `version` does not match the running model are
discarded at load and the count is logged. Values carry meaning by position, so
reading another model's rows would silently produce wrong numbers.

## Example

`examples/plugins/recency.py` scores by how recently a program last ran,
halving every 30 minutes of model time. It is deliberately weak: it exists as a
floor to measure the built-in models against.

`examples/plugins/delta.py` learns, with the delta rule, which programs come
into use next from the set in use now (numpy). `--record PATH` saves the tick
stream, and `examples/plugins/replay.py PATH` compares recency and delta on it
offline, by the rank each gave to the programs that actually came into use.
`cargo xtask bench accuracy --predictor PATH [--predictor-arg ARG]...` runs the
benchmark with a plugin, and notes it if the daemon fell back to the built-in
predictor during the run.
