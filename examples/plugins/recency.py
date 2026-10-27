#!/usr/bin/env python3
"""Predict by recency: what ran lately will run again.

A predictor plugin for preload-ng, and deliberately a simple one. It exists to
be a floor for comparison — if the built-in Markov chain cannot beat "recently
used is used again", the case for keeping the Markov chain is worth
re-examining.

    [system.predictor]
    command = "/usr/libexec/preload-ng/recency.py"
    user = "nobody"
    timeout_ms = 5000

Score for a program is `0.5 ** (age / half_life)`, where age is how many seconds
of model time have passed since it last stopped running. Something that just
exited scores near 1.0; something last seen an hour ago scores near 0. Programs
currently running score 0, matching the built-in predictor — they are already in
memory, so there is nothing to prefetch.

## Protocol

Newline-delimited JSON, bidirectional. The daemon writes `hello`, then one
`tick` per cycle, and expects one `scores` per tick:

    <- {"type":"hello","protocol":1,"role":"predictor"}
    -> {"type":"ready","name":"recency","protocol":1}
    <- {"type":"tick","scan_id":42,"model_time":840,"cycle_secs":20,
        "running":["/usr/bin/vim"],"started":[],"stopped":["/usr/bin/git"],
        "new_exes":[],"seen":["/usr/bin/vim","/usr/bin/git"]}
    -> {"type":"scores","scan_id":42,"exes":[["/usr/bin/git",0.98]]}

`scan_id` must be echoed back. The daemon discards responses carrying any other
value, so a late answer cannot be applied to the wrong cycle.

Scores must be within 0.0 to 1.0; anything else is dropped element-wise, not
clamped. Paths must be absolute.

An answer that does not arrive within the daemon's timeout means the built-in
predictor is used for that cycle, and the daemon counts the fallback. Being
slow is not an error, but it is visible.

## State

The plugin keeps its own model — here, just the last-seen time per program — and
persists nothing. preload-ng does not save plugin state: a model held by another
process is that process's own business, and the daemon cannot see inside it. A
plugin that wants to survive restarts should write its own file.

Ticks arrive even while prefetching is disabled, so the model keeps learning
through those cycles; the daemon simply does not collect the answer.

Anything on stderr is forwarded to the daemon's log.
"""

import json
import sys

# How long until a program's score halves, in seconds of model time. Model time
# advances by one cycle per tick, so with the default 20s cycle this is 30
# minutes of daemon uptime rather than 30 minutes of wall clock.
HALF_LIFE_SECONDS = 1800.0

PROTOCOL = 1


def emit(message: dict) -> None:
    """Write one NDJSON message. Flush, or the daemon waits out its timeout."""
    json.dump(message, sys.stdout)
    sys.stdout.write("\n")
    sys.stdout.flush()


def warn(message: str) -> None:
    emit({"type": "warning", "message": message})


class Recency:
    def __init__(self) -> None:
        # path -> model_time when it was last seen running
        self.last_seen: dict[str, int] = {}

    def observe(self, tick: dict) -> None:
        now = tick.get("model_time", 0)
        # Anything running now, or that stopped during this cycle, was in use as
        # of now. `started` is a subset of `running` but costs nothing to fold in.
        # `seen` adds programs fanotify saw that were never in `running`, such as
        # one that ran for a few milliseconds. Older daemons do not send it.
        for path in (
            tick.get("running", []) + tick.get("stopped", []) + tick.get("seen", [])
        ):
            self.last_seen[path] = now
        # A newly discovered program has no history. Treat first sight as use, so
        # it starts with a high score rather than being invisible until it runs
        # a second time.
        for path in tick.get("new_exes", []):
            self.last_seen.setdefault(path, now)

    def score(self, tick: dict) -> list[tuple[str, float]]:
        now = tick.get("model_time", 0)
        running = set(tick.get("running", []))

        scores = []
        for path, seen in self.last_seen.items():
            if path in running:
                # Already in memory; nothing to prefetch. The built-in predictor
                # scores running programs 0 for the same reason.
                continue
            age = max(0, now - seen)
            score = 0.5 ** (age / HALF_LIFE_SECONDS)
            # Below this the entry cannot win a budget slot anyway, and sending
            # it costs a line of JSON every cycle.
            if score >= 1e-4:
                scores.append((path, round(score, 6)))
        return scores


def main() -> int:
    hello = sys.stdin.readline()
    if hello.strip():
        try:
            parsed = json.loads(hello)
        except ValueError as err:
            print(f"unparseable hello: {err}", file=sys.stderr)
            return 1
        if parsed.get("protocol") != PROTOCOL:
            print(
                f"daemon speaks protocol {parsed.get('protocol')}, "
                f"this plugin speaks {PROTOCOL}",
                file=sys.stderr,
            )
            return 1
        if parsed.get("role") != "predictor":
            print(f"unexpected role {parsed.get('role')!r}", file=sys.stderr)
            return 1

    emit({"type": "ready", "name": "recency", "protocol": PROTOCOL})

    model = Recency()
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            tick = json.loads(line)
        except ValueError as err:
            warn(f"unparseable tick: {err}")
            continue
        if tick.get("type") != "tick":
            continue

        model.observe(tick)
        # Echo scan_id back. Without it the daemon cannot tell this answer from
        # a late one for an earlier cycle, and drops it.
        emit(
            {
                "type": "scores",
                "scan_id": tick.get("scan_id", 0),
                "exes": model.score(tick),
            }
        )

    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except KeyboardInterrupt:
        sys.exit(0)
    except BrokenPipeError:
        # The daemon went away.
        sys.exit(0)
