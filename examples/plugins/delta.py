#!/usr/bin/env python3
"""Predict which programs come into use next, with the delta rule.

A predictor plugin for preload-ng. It learns a transition between sets: from
"these programs are in use now" to "these programs come into use next cycle".

    [system.predictor]
    command = "/usr/libexec/preload-ng/delta.py"
    user = "nobody"
    timeout_ms = 5000

## Model

    state   k_t   programs in use at tick t (`running` + `seen`), plus a bias
                  column that is always on; each active column weighs 1/R
    target  v_t   programs in use at t+1 that were not at t
    memory  S     a linear map; S k_t estimates, per program, the chance that
                  it comes into use next cycle

After tick t+1 arrives, the error e = v_t - S k_t is shared by every active
column j, and each moves by e / n_j, where n_j counts how often column j has
been active. That is least-mean-squares with the 1/n step that converges to the
least-squares solution, so there is no learning rate to tune. Because the error
is shared, programs that predict the same thing do not count the same evidence
twice, which the pairwise Markov chain does when it combines pairs.

A cycle in which nothing new comes into use is a target too (v_t is empty),
which keeps the estimates from drifting upward.

`seen` matters: a program that fanotify saw for a few milliseconds is never in
`running`, but it was used, and its coming into use is exactly what should be
predicted.

Programs currently running score 0 and are left out, as in the built-in
predictor. Every other program the plugin has seen gets at least 1e-6, the
built-in predictor's floor, so the candidate set matches it and only the order
differs.

`--record PATH` appends every tick as received, for offline comparison with
`replay.py`.

The model is linear, so it cannot express "C follows only when A and B are both
in use"; each program's contribution adds. The pairwise Markov chain cannot
express that either.
"""

import json
import sys

import numpy as np

PROTOCOL = 1
FLOOR = 1e-6
BIAS = "<bias>"


def emit(message: dict) -> None:
    json.dump(message, sys.stdout)
    sys.stdout.write("\n")
    sys.stdout.flush()


def in_use(tick: dict) -> set[str]:
    return set(tick.get("running", [])) | set(tick.get("seen", []))


class Delta:
    def __init__(self) -> None:
        self.index: dict[str, int] = {BIAS: 0}
        self.paths: list[str] = [BIAS]
        self.memory = np.zeros((1, 1))
        self.visits = np.zeros(1)
        # Columns active at the previous tick, waiting for their target.
        self.pending: list[int] | None = None
        self.previous: set[str] = set()

    def _id(self, path: str) -> int:
        i = self.index.get(path)
        if i is not None:
            return i
        i = len(self.paths)
        self.index[path] = i
        self.paths.append(path)
        if i >= self.memory.shape[0]:
            size = max(2 * self.memory.shape[0], i + 1)
            grown = np.zeros((size, size))
            grown[: self.memory.shape[0], : self.memory.shape[1]] = self.memory
            self.memory = grown
            visits = np.zeros(size)
            visits[: self.visits.shape[0]] = self.visits
            self.visits = visits
        return i

    def _state(self, using: set[str]) -> list[int]:
        return [0] + [self._id(path) for path in sorted(using)]

    def predict_vector(self, active: list[int]) -> np.ndarray:
        n = len(self.paths)
        return self.memory[:n, active].mean(axis=1)

    def observe(self, tick: dict) -> None:
        using = in_use(tick)
        # Give every path a row before sizing the target.
        for path in sorted(using) + tick.get("new_exes", []):
            self._id(path)
        if self.pending is not None:
            target = np.zeros(len(self.paths))
            for path in using - self.previous:
                target[self._id(path)] = 1.0
            n = len(self.paths)
            error = target - self.predict_vector(self.pending)
            for j in self.pending:
                self.visits[j] += 1
                self.memory[:n, j] += error / self.visits[j]
        self.pending = self._state(using)
        self.previous = using

    def scores(self, tick: dict) -> dict[str, float]:
        running = set(tick.get("running", []))
        active = self.pending if self.pending is not None else self._state(in_use(tick))
        estimate = np.clip(self.predict_vector(active), 0.0, 1.0)
        return {
            path: max(float(estimate[i]), FLOOR)
            for i, path in enumerate(self.paths)
            if i != 0 and path not in running
        }

    def score(self, tick: dict) -> list[tuple[str, float]]:
        return [(path, round(p, 6)) for path, p in self.scores(tick).items()]


def main() -> int:
    record = None
    args = sys.argv[1:]
    if args[:1] == ["--record"] and len(args) >= 2:
        record = open(args[1], "a", encoding="utf-8")

    hello = sys.stdin.readline()
    if hello.strip():
        parsed = json.loads(hello)
        if parsed.get("protocol") != PROTOCOL or parsed.get("role") != "predictor":
            print(f"unexpected hello: {hello.strip()}", file=sys.stderr)
            return 1
    emit({"type": "ready", "name": "delta", "protocol": PROTOCOL})

    model = Delta()
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            tick = json.loads(line)
        except ValueError as err:
            emit({"type": "warning", "message": f"unparseable tick: {err}"})
            continue
        if tick.get("type") != "tick":
            continue
        if record is not None:
            record.write(line + "\n")
            record.flush()
        model.observe(tick)
        emit({"type": "scores", "scan_id": tick.get("scan_id", 0), "exes": model.score(tick)})
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (KeyboardInterrupt, BrokenPipeError):
        sys.exit(0)
