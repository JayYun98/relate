#!/usr/bin/env python3
"""Replay GE-01 via Relate CLI; print full plan records or warm query samples."""
import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import statistics
import subprocess

QUERY = (
    "MATCH (a:Seed)-[:E]->(b:Mid)-[:F]->(c:End) "
    "WHERE a <> c RETURN count(*) AS n"
)
CASES = {
    "hub": (65_536, 256, True),
    "balanced": (65_536, 256, False),
    "low_hub": (512, 256, True),
    "low_balanced": (512, 256, False),
    "large_hub": (262_144, 1024, True),
    "large_balanced": (262_144, 1024, False),
}
DEFAULT_CASES = ["hub", "balanced", "low_hub", "low_balanced"]


def fixture(n, seeds, hub):
    yield f"UNWIND range(0, {seeds - 1}) AS i CREATE (:Seed {{i:i, gate:0}})"
    width = n if hub else n // seeds
    for first in range(0, n, min(4096, width)):
        last = min(first + min(4096, width), n) - 1
        seed = 0 if hub else first // width
        yield (
            f"MATCH (a:Seed {{i:{seed}}}) UNWIND range({first},{last}) AS i "
            "CREATE (a)-[:E {i:i}]->(:Mid {i:i})-[:F {i:i}]->(:End {gate:i % 2})"
        )


def quantiles(ns):
    ns = sorted(ns)
    return {
        "min": ns[0],
        "median": statistics.median(ns),
        "p95_nearest_rank": ns[math.ceil(len(ns) * 0.95) - 1],
        "max": ns[-1],
    }


def run(binary, name, threads, phase, rounds):
    n, seeds, hub = CASES[name]
    setup = list(fixture(n, seeds, hub))
    if phase in ("profile", "trace"):
        samples = sorted({0, n - 1, *(v for v in (2, 254, 256, 1022, 1023, 1024, 4094, 4096) if v < n)})
        ids = "[" + ",".join(map(str, samples)) + "]"
        # The reference scans by relationship properties independently of the count predicate.
        ref = (
            f"MATCH ()-[r:E]->(b:Mid)-[s:F]->() WHERE r.i IN {ids} AND r.i = s.i "
            "RETURN r.i AS i, id(r) AS r, id(s) AS s ORDER BY i"
        )
        sample_query = QUERY.replace("[:E]", "[r:E]").replace("[:F]", "[s:F]").replace(
            "RETURN count(*) AS n", f"AND b.i IN {ids} RETURN b.i AS i, id(r) AS r, id(s) AS s ORDER BY i"
        )
        queries = ["PROFILE " + QUERY]
        if phase == "profile":
            queries += [ref, sample_query]
    else:
        queries = [QUERY] * (5 + rounds)
    payload = ";\n".join(setup + queries) + ";\n"
    cmd = [binary, "query", "--mode", "jsonl", "--timings", "--no-agent-mode"]
    env = {**os.environ, "DO_NOT_TRACK": "1", "RELATE_QUERY_THREADS": str(threads)}
    env.pop("GE01_TRACE", None)
    if phase == "trace":
        env["GE01_TRACE"] = "1"
    proc = subprocess.run(cmd, input=payload, text=True, capture_output=True, check=True, timeout=35,
                          env=env)
    groups, rows = [], []
    for line in proc.stdout.splitlines():
        row = json.loads(line)
        if "timings" in row:
            groups.append((rows, row["timings"]))
            rows = []
        else:
            rows.append(row)
    assert len(groups) == len(setup) + len(queries) and not rows, (
        len(groups), len(setup) + len(queries), rows[:2], proc.stderr
    )
    results = groups[len(setup):]
    out = {"case": name, "threads_env": threads, "phase": phase, "seeds": seeds,
           "edges_per_hop": n, "seed_degree": n if hub else n // seeds, "expected_n": n,
           "payload_sha256": hashlib.sha256(payload.encode()).hexdigest(), "query": QUERY,
           "stderr": proc.stderr}
    if phase in ("profile", "trace"):
        rows = results[0][0]
        assert rows[:-1] == [{"n": n}] and "plan" in rows[-1], rows
        expand = rows[-1]["plan"]["children"][0]["args"]
        assert "strategy: MorselPipeline" in expand["Details"] and expand.get("KernelRung") != "walker", expand
        assert expand["Details"].startswith("(a:Seed)-[:E]->(b:Mid)-[:F]->(c:End)") and not expand.get("StartBackward", False), expand
        assert expand["NeighborWalks"] == 2 * n and expand["Rows"] == n, expand
        if phase == "profile":
            ref_rows, sample_rows = results[1][0], results[2][0]
            assert ref_rows == sample_rows and [r["i"] for r in sample_rows] == samples, (ref_rows, sample_rows)
            assert len({r[k] for k in ("r", "s") for r in sample_rows}) == 2 * len(samples)
            out.update(profile_rows=rows, identity_samples=sample_rows,
                       identity_oracle="independent relationship property cross-check")
        if phase == "trace":
            import re
            trace = {}
            for line in proc.stderr.splitlines():
                if not line.startswith("GE01 "):
                    continue
                worker, hops = line.removeprefix("GE01 ").split(" ", 1)
                assert worker not in trace, line
                trace[worker] = [{k: int(v) for k, v in re.findall(r"(\w+): (\d+)", chunk)}
                                 for chunk in re.findall(r"Ge01Hop \{([^}]+)\}", hops)]
            assert trace and all(len(hops) == 2 for hops in trace.values()), trace
            assert sum(hops[0]["supernode_rows"] for hops in trace.values()) == int(hub and n > 1024)
            assert sum(hop["unbatched_accepted"] + hop["guarded_accepted"]
                       for hops in trace.values() for hop in hops) == 2 * n
            out.update(profile_rows=rows, worker_hops=trace)
    else:
        assert all(rows == [{"n": n}] for rows, _ in results), results[:3]
        timings = [t for _, t in results[5:]]
        out.update(raw=timings, execute_ms=quantiles([t["execute_ms"] for t in timings]))
    return out


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("binary", type=lambda x: str(Path(x).resolve()))
    p.add_argument("phase", choices=("profile", "trace", "timing"))
    p.add_argument("--cases", nargs="+", choices=CASES, default=DEFAULT_CASES)
    p.add_argument("--threads", nargs="+", type=int, default=[1, 4, 8])
    p.add_argument("--rounds", type=int, default=25)
    args = p.parse_args()
    print(json.dumps({"binary": args.binary, "sha256": hashlib.sha256(Path(args.binary).read_bytes()).hexdigest(), "argv": vars(args)}), flush=True)
    for k, name in enumerate(args.cases):
        for threads in (args.threads if k % 2 == 0 else args.threads[::-1]):
            print(json.dumps(run(args.binary, name, threads, args.phase, args.rounds)), flush=True)
