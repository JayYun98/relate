"""Summarize three GE-01 timing runs and apply the predeclared p95 gate."""
import argparse
import collections
import json
import math
import pathlib
import statistics

LIMITS = {
    "hub": 0.75,
    "large_hub": 0.75,
    "balanced": 1.05,
    "large_balanced": 1.05,
    "low_hub": 1.05,
    "low_balanced": 1.05,
}
MODES = ("Row", "Edge", "Span")


def read(path):
    result = collections.defaultdict(dict)
    for line in path.read_text().splitlines():
        r = json.loads(line)
        assert r["phase"] == "timing" and r["threads"] == 4
        cell = result[r["case"], r["mode"]]
        assert r["round"] not in cell and r["elapsed_ns"] > 0
        cell[r["round"]] = r["elapsed_ns"]
    assert set(result) == {(case, mode) for case in LIMITS for mode in MODES}
    first = next(iter(result.values()))
    assert len(first) == 151 and all(v.keys() == first.keys() for v in result.values())
    return result


def stats(values):
    samples = sorted(values)
    return {
        "n": len(samples),
        "median_ns": statistics.median(samples),
        "p95_ns": samples[math.ceil(0.95 * len(samples)) - 1],
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("runs", type=pathlib.Path, nargs=3)
    args = parser.parse_args()
    runs = [read(path) for path in args.runs]
    by_case = {}
    for case, limit in LIMITS.items():
        pooled = {m: [] for m in MODES}
        sessions = []
        for run in runs:
            for mode in MODES:
                pooled[mode].extend(run[case, mode].values())
            sessions.append({m: stats(run[case, m].values()) for m in MODES})
        all_stats = {m: stats(v) for m, v in pooled.items()}

        def ratio(table):
            return table["Span"]["p95_ns"] / table["Row"]["p95_ns"]

        session_passes = sum(ratio(s) <= limit for s in sessions)
        by_case[case] = {
            "p95_ratio_limit": limit,
            "session_passes": session_passes,
            "sessions": sessions,
            "pooled": all_stats,
            "p95_ratio": ratio(all_stats),
            "pass": session_passes >= 2 and ratio(all_stats) <= limit,
        }
    print(json.dumps({"pass": all(c["pass"] for c in by_case.values()), "cases": by_case}, indent=2))


if __name__ == "__main__":
    main()
