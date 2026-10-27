#!/usr/bin/env python3
"""Compare predictor plugins offline on a recorded tick stream.

    delta.py --record ticks.ndjson     # record while the daemon runs
    replay.py ticks.ndjson             # then compare

Each predictor sees the ticks in order. Before learning from tick t, the scores
it gave at tick t-1 are checked against what actually came into use at t
(in use at t but not at t-1; "in use" is `running` plus `seen`). For every
program that came into use, its rank among the scored programs is recorded.

Reported, over all such programs:

- recall@k  the share ranked within the top k
- MRR       the mean of 1/rank (0 when the program was not scored at all)

Neither depends on the prefetch budget or on unrelated opens elsewhere on the
machine, and the same stream gives the same numbers every time.
"""

import importlib.util
import json
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
# Importing the plugins must not leave __pycache__ next to them.
sys.dont_write_bytecode = True
KS = (1, 5, 10, 20)


def load(name: str):
    spec = importlib.util.spec_from_file_location(name, HERE / f"{name}.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def in_use(tick: dict) -> set[str]:
    return set(tick.get("running", [])) | set(tick.get("seen", []))


def ranks(scores: dict[str, float], targets: set[str]) -> list[float]:
    # Ties share the worst rank among them, so a flat predictor gets no credit.
    ordered = sorted(scores.values(), reverse=True)
    out = []
    for path in targets:
        if path not in scores:
            out.append(float("inf"))
            continue
        s = scores[path]
        out.append(float(sum(1 for v in ordered if v >= s)))
    return out


def evaluate(model, ticks: list[dict]) -> dict:
    all_ranks: list[float] = []
    previous_scores = None
    previous_use: set[str] = set()
    for tick in ticks:
        use = in_use(tick)
        if previous_scores is not None:
            targets = use - previous_use
            all_ranks += ranks(previous_scores, targets)
        model.observe(tick)
        previous_scores = dict(model.score(tick))
        previous_use = use
    n = len(all_ranks)
    result = {"targets": n}
    for k in KS:
        result[f"recall@{k}"] = sum(1 for r in all_ranks if r <= k) / n if n else 0.0
    result["MRR"] = sum(1 / r for r in all_ranks) / n if n else 0.0
    return result


def main() -> int:
    if len(sys.argv) != 2:
        print(__doc__, file=sys.stderr)
        return 2
    ticks = []
    with open(sys.argv[1], encoding="utf-8") as f:
        for line in f:
            line = line.strip()
            if line:
                tick = json.loads(line)
                if tick.get("type") == "tick":
                    ticks.append(tick)
    print(f"{len(ticks)} ticks")
    header = ["predictor", "targets"] + [f"recall@{k}" for k in KS] + ["MRR"]
    print("  ".join(f"{h:>10}" for h in header))
    for name, factory in (
        ("recency", lambda: load("recency").Recency()),
        ("delta", lambda: load("delta").Delta()),
    ):
        r = evaluate(factory(), ticks)
        cells = [name, str(r["targets"])] + [f"{r[f'recall@{k}']:.3f}" for k in KS] + [f"{r['MRR']:.3f}"]
        print("  ".join(f"{c:>10}" for c in cells))
    return 0


if __name__ == "__main__":
    sys.exit(main())
