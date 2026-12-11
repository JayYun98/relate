#!/usr/bin/env python3
"""Compare one Relate PROFILE result from each build without printing query data."""

import argparse
import json
import math
import re
from pathlib import Path


METRICS = {
    "rows": "Rows", "db_hits": "DbHits", "node_reads": "NodeReads",
    "neighbor_walks": "NeighborWalks", "memory_bytes": "MemoryBytes",
    "peak_working_set_bytes": "PeakWorkingSetBytes",
}


def number(value):
    return value if (
        type(value) is int or type(value) is float and math.isfinite(value)
    ) else None


def operator(node, wire):
    name = node.get("operatorType" if wire else "operator")
    if not isinstance(name, str) or not re.fullmatch(r"[A-Za-z][A-Za-z0-9_+./ -]{0,79}", name):
        raise ValueError("invalid plan operator name")
    return name


def split_capture(records):
    if len(records) == 1 and "rows" in records[0]:
        envelope = records[0]
        if not isinstance(envelope["rows"], list) or envelope.get("errors") or envelope.get("error"):
            raise ValueError("expected one complete agent JSON envelope")
        if envelope.get("truncated") or "rowCap" in envelope:
            raise ValueError("truncated rows cannot establish result equality")
        return envelope, envelope["rows"]

    # For one CLI PROFILE, rows precede the plan, then an optional row cap
    # marker and timing trailer. Column names in the row prefix are arbitrary.
    last = records[-1]
    if set(last) == {"timings", "planCache"}:
        if not isinstance(last["timings"], dict) or not isinstance(last["planCache"], str):
            raise ValueError("invalid timing trailer")
        records = records[:-1]
    if not records:
        raise ValueError("missing terminal plan line")
    envelope = records[-1]
    if set(envelope) == {"rowCap"}:
        raise ValueError("truncated rows cannot establish result equality")
    if (set(envelope) != {"plan", "queryType", "notifications"}
            or not isinstance(envelope["queryType"], str)
            or not isinstance(envelope["notifications"], list)):
        raise ValueError("expected a terminal plan line after the result rows")
    return envelope, records[:-1]


def read_capture(path):
    records = [json.loads(line) for line in Path(path).read_text().splitlines() if line.strip()]
    if not records or not all(isinstance(row, dict) for row in records):
        raise ValueError("expected JSONL objects")
    envelope, rows = split_capture(records)
    plan = envelope.get("plan")
    if not isinstance(plan, dict):
        raise ValueError("missing plan object")
    if "schema" in plan:
        if plan["schema"] != "relate.plan/v1" or plan.get("profiled") is not True:
            raise ValueError("expected a profiled relate.plan/v1 plan")
        route, root = "relate.plan/v1", plan.get("root")
    else:
        route, root = "wire", plan
    if not isinstance(root, dict):
        raise ValueError("the plan root is missing")
    if route == "wire":
        def has_actual(node):
            args = node.get("args") or {}
            return ("TimeNs" in args or any(key in args for key in METRICS.values())
                    or any(has_actual(child) for child in node.get("children", [])))
        if not has_actual(root):
            raise ValueError("wire capture lacks runtime PROFILE metrics")
    return route, root, rows


def compare(base, head):
    reports = []
    base_route, base_root, base_rows = base
    head_route, head_root, head_rows = head
    if base_route != head_route:
        raise ValueError("compare captures from the same plan surface")
    wire = base_route == "wire"

    def walk(before, after, path):
        left = operator(before, wire) if before is not None else None
        right = operator(after, wire) if after is not None else None
        row = {"path": path, "before_operator": left, "after_operator": right}
        reports.append(row)
        if left != right:
            row["alignment"] = "changed_subtree"
            return
        row["alignment"] = "same_position_and_operator"
        before_m = before.get("args" if wire else "actual") or {}
        after_m = after.get("args" if wire else "actual") or {}
        metrics = {}
        for name, wire_key in METRICS.items():
            a, b = (number(item.get(wire_key if wire else name)) for item in (before_m, after_m))
            if a is not None or b is not None:
                metrics[name] = {"before": a, "after": b, "delta": b - a if a is not None and b is not None else None}
        row["metrics"] = metrics
        estimate = [number(node.get("args", {}).get("EstimatedRows") if wire else node.get("estimated_rows"))
                    for node in (before, after)]
        if any(n is not None for n in estimate):
            row["estimated_rows"] = {"before": estimate[0], "after": estimate[1]}
        if wire:
            # Rung labels are known executor families; do not print descriptions.
            rungs = [item.get("KernelRung") for item in (before_m, after_m)]
            if all(item is None or isinstance(item, str) and re.fullmatch(r"[a-z][a-z0-9_-]{0,63}", item)
                   for item in rungs) and any(rungs):
                row["kernel_rung"] = {"before": rungs[0], "after": rungs[1]}
        l_children, r_children = (node.get("children", []) for node in (before, after))
        for i in range(max(len(l_children), len(r_children))):
            walk(l_children[i] if i < len(l_children) else None,
                 r_children[i] if i < len(r_children) else None, path + [i])

    walk(base_root, head_root, [])
    # Python equates bool/int and int/float. Compare wire values with their JSON types.
    equal = json.dumps(base_rows, sort_keys=True) == json.dumps(head_rows, sort_keys=True)
    return {"schema": "relate.profile_comparison/v1", "plan_surface": base_route,
            "rows": {"before": len(base_rows), "after": len(head_rows), "identical_in_order": equal},
            "operators": reports}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("baseline", help="one profiled query capture in JSONL")
    parser.add_argument("patched", help="one profiled query capture in the same format")
    args = parser.parse_args()
    try:
        report = compare(read_capture(args.baseline), read_capture(args.patched))
    except (OSError, ValueError, TypeError, AttributeError, RecursionError):
        parser.exit(2, "invalid or incompatible PROFILE captures\n")
    print(json.dumps(report, indent=2, allow_nan=False))
    return 0 if report["rows"]["identical_in_order"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
