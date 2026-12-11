"""Inspect paired Relate tool attempts in a disposable graph of safe metadata."""

import argparse
import json
import os
import re
import subprocess
from pathlib import Path


IMPORT = """
UNWIND $events AS e
MERGE (r:Run {key: e.arm})
MERGE (c:Case {key: e.case})
MERGE (t:Trace {key: e.trace_id})
MERGE (a:Attempt {key: e.trace_id + ':' + e.span_id})
SET a.ordinal = e.attempt, a.dbReads = e.db_reads
MERGE (p:QueryShape {key: e.query_shape})
MERGE (l:LogicalCall {caseKey: e.case, callKey: e.tool_call})
MERGE (r)-[:RAN]->(c)
MERGE (r)-[:RECORDED]->(t)
MERGE (t)-[:FOR_CASE]->(c)
MERGE (t)-[:HAS_ATTEMPT]->(a)
MERGE (a)-[:FOR_CALL]->(l)
MERGE (a)-[:USED_SHAPE]->(p);
"""

COMPARE = """
MATCH (:Run {key: 'base'})-[:RECORDED]->(b:Trace)-[:FOR_CASE]->(c:Case)
MATCH (:Run {key: 'head'})-[:RECORDED]->(h:Trace)-[:FOR_CASE]->(c)
MATCH (b)-[:HAS_ATTEMPT]->(ba:Attempt)-[:USED_SHAPE]->(p:QueryShape)
MATCH (ba)-[:FOR_CALL]->(l:LogicalCall)
WITH c, b, h, p, l, count(ba) AS baseAttempts, sum(ba.dbReads) AS baseReads
MATCH (h)-[:HAS_ATTEMPT]->(ha:Attempt)-[:USED_SHAPE]->(p)
MATCH (ha)-[:FOR_CALL]->(l)
WITH c, b, h, p, l, baseAttempts, baseReads, count(ha) AS headAttempts, sum(ha.dbReads) AS headReads
WHERE headAttempts > baseAttempts AND headReads > baseReads
RETURN c.key AS case_id, l.callKey AS tool_call, p.key AS query_shape, b.key AS base_trace_id, h.key AS head_trace_id,
       baseAttempts, headAttempts, baseReads, headReads
ORDER BY case_id, tool_call, query_shape;
"""

FIELDS = ("arm", "case", "tool_call", "trace_id", "span_id", "attempt", "query_shape", "db_reads")


def import_rows(events):
    if not isinstance(events, list) or not events:
        raise ValueError("expected a nonempty JSON list")
    rows, attempts, ordinals, roots = [], set(), set(), {}
    for event in events:
        if not isinstance(event, dict) or any(k not in event for k in FIELDS):
            raise ValueError("invalid event")
        row = {key: event[key] for key in FIELDS}
        if row["arm"] not in ("base", "head"):
            raise ValueError("invalid arm")
        for key, pattern in (("case", "[A-Za-z0-9_.-]{1,64}"), ("tool_call", "[A-Za-z0-9_.-]{1,64}"),
                             ("query_shape", "[a-z0-9_.-]{1,64}"),
                             ("trace_id", "[a-f0-9]{32}"), ("span_id", "[a-f0-9]{16}")):
            if not isinstance(row[key], str) or not re.fullmatch(pattern, row[key]):
                raise ValueError("invalid identifier")
        for key in ("trace_id", "span_id"):
            if not any(c != "0" for c in row[key]):
                raise ValueError("zero OTel ID")
        for key in ("attempt", "db_reads"):
            if type(row[key]) is not int or not (int(key == "attempt") <= row[key] <= 10**12):
                raise ValueError("invalid nonnegative counter")
        identity = row["trace_id"], row["span_id"]
        ordinal = row["trace_id"], row["tool_call"], row["attempt"]
        root = row["arm"], row["case"]
        if identity in attempts or ordinal in ordinals or roots.get(row["trace_id"], root) != root:
            raise ValueError("duplicate span or conflicting trace")
        attempts.add(identity)
        ordinals.add(ordinal)
        roots[row["trace_id"]] = root
        rows.append(row)
    if len(set(roots.values())) != len(roots):
        raise ValueError("expected one trace per arm and case")
    return rows


def inspect(relate, events):
    rows = import_rows(events)
    # Parameterize all values; extra fields are dropped before spawning Relate.
    result = subprocess.run(
        [relate, "query", "--database", ":memory:", "--mode", "jsonl",
         "--no-agent-mode", "--param", "events=" + json.dumps(rows, separators=(",", ":"))],
        input=IMPORT + COMPARE, capture_output=True, check=False, text=True,
        timeout=15, env={**os.environ, "DO_NOT_TRACK": "1"},
    )
    if result.returncode:
        raise ValueError("Relate failed to execute the lineage example")
    return [json.loads(line) for line in result.stdout.splitlines() if line]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("events", type=Path, help="sanitized JSON array, one trace per case and arm")
    parser.add_argument("--relate", default="relate")
    args = parser.parse_args()
    try:
        print(json.dumps(inspect(args.relate, json.loads(args.events.read_text())), indent=2))
    except (OSError, ValueError, subprocess.TimeoutExpired):
        parser.exit(2, "invalid trace metadata or query failed\n")


if __name__ == "__main__":
    main()
