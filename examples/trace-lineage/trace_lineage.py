"""Compare sanitized query attempts in an in-memory Relate graph."""

import argparse
import io
import json
import os
import re
import subprocess
import tempfile
from pathlib import Path

IMPORT = """
UNWIND $events AS e
MERGE (r:Run {key: e.arm})
MERGE (c:Case {key: e.case})
MERGE (t:Trace {key: e.trace_id})
MERGE (p:QueryShape {key: e.query_shape})
MERGE (l:LogicalCall {caseKey: e.case, callKey: e.tool_call})
MERGE (r)-[:RAN]->(c)
MERGE (r)-[:RECORDED]->(t)
MERGE (t)-[:FOR_CASE]->(c)
CREATE (a:Attempt {key: e.trace_id + ':' + e.span_id, ordinal: e.attempt, dbReads: e.db_reads})
CREATE (t)-[:HAS_ATTEMPT]->(a), (a)-[:FOR_CALL]->(l), (a)-[:USED_SHAPE]->(p);
"""

AGGREGATE = """
MATCH (r:Run)-[:RECORDED]->(t:Trace)-[:FOR_CASE]->(c:Case)
MATCH (t)-[:HAS_ATTEMPT]->(a:Attempt)-[:FOR_CALL]->(l:LogicalCall)
MATCH (a)-[:USED_SHAPE]->(p:QueryShape)
WITH r, c, l, p, t, count(a) AS attempts, count(a.dbReads) AS measured, sum(a.dbReads) AS reads
RETURN r.key AS arm, c.key AS case_id, l.callKey AS tool_call, p.key AS query_shape,
       t.key AS trace_id, attempts, CASE WHEN measured = attempts THEN reads ELSE null END AS db_reads;
"""

ARMS = ("base", "head")
MAX_INPUT_BYTES = 4 * 1024**2
MAX_ROWS = 5000
MAX_COUNTER = 10**12
IDENTIFIERS = {
    "case": r"[A-Za-z0-9_.-]{1,64}",
    "tool_call": r"[A-Za-z0-9_.-]{1,64}",
    "query_shape": r"[a-z0-9_.-]{1,64}",
    "trace_id": r"[a-f0-9]{32}",
    "span_id": r"[a-f0-9]{16}",
}
GROUP_KEY = ("case_id", "tool_call", "query_shape")


class InvalidInput(ValueError):
    pass


def import_rows(events):
    if not isinstance(events, list) or not events:
        raise InvalidInput("expected a nonempty JSON array")
    return validate_rows(((None, events),))


def validate_rows(sources):
    rows, spans, ordinals, roots = [], set(), set(), {}
    for arm, events in sources:
        for event in events:
            if len(rows) == MAX_ROWS:
                raise InvalidInput(f"row limit is {MAX_ROWS} total")
            if not isinstance(event, dict):
                raise InvalidInput("expected a JSON object per row")
            if arm is None:
                if event.get("arm") not in ARMS:
                    raise InvalidInput("expected a base or head arm")
            elif event.get("arm", arm) != arm:
                raise InvalidInput("row arm conflicts with input flag")
            row = {"arm": arm if arm is not None else event["arm"]}
            for key, pattern in IDENTIFIERS.items():
                value = event.get(key)
                if not isinstance(value, str) or not re.fullmatch(pattern, value):
                    raise InvalidInput(f"invalid {key} identifier")
                row[key] = value
            trace_id, span_id = row["trace_id"], row["span_id"]
            if trace_id == "0" * 32 or span_id == "0" * 16:
                raise InvalidInput("zero trace or span ID")
            attempt, reads = event.get("attempt"), event.get("db_reads")
            if type(attempt) is not int or not 1 <= attempt <= MAX_COUNTER:
                raise InvalidInput("invalid attempt counter")
            if (arm is None or reads is not None) and (
                type(reads) is not int or not 0 <= reads <= MAX_COUNTER
            ):
                raise InvalidInput("invalid db_reads counter")
            row.update(attempt=attempt, db_reads=reads)

            span = trace_id, span_id
            ordinal = trace_id, row["tool_call"], attempt
            root = row["arm"], row["case"]
            if span in spans or ordinal in ordinals:
                raise InvalidInput("duplicate span or attempt ordinal")
            if roots.setdefault(trace_id, root) != root:
                raise InvalidInput("expected one distinct trace per arm and case")
            spans.add(span)
            ordinals.add(ordinal)
            rows.append(row)
    if len(set(roots.values())) != len(roots):
        raise InvalidInput("expected one distinct trace per arm and case")
    return rows


def read_input(path):
    try:
        with path.open("rb") as source:
            data = source.read(MAX_INPUT_BYTES + 1)
    except OSError:
        raise InvalidInput("could not read input file") from None
    if len(data) > MAX_INPUT_BYTES:
        raise InvalidInput(f"file size limit is {MAX_INPUT_BYTES} bytes")
    return data


def unique_object(items):
    result = dict(items)
    if len(result) != len(items):
        raise InvalidInput("duplicate JSON key")
    return result


def invalid_constant(_):
    raise InvalidInput("invalid JSON constant")


def parse_json(data):
    try:
        return json.loads(data.decode("utf-8"), object_pairs_hook=unique_object,
                          parse_constant=invalid_constant)
    except (ValueError, RecursionError):
        raise InvalidInput("expected valid UTF-8 JSON with unique object keys") from None


def read_jsonl(path):
    for line in io.BytesIO(read_input(path)):
        yield parse_json(line)


def aggregate(relate, rows):
    with tempfile.TemporaryDirectory() as directory:
        with tempfile.NamedTemporaryFile(
            mode="w", encoding="utf-8", dir=directory, delete=False
        ) as params:
            json.dump(rows, params, separators=(",", ":"))
            source = Path(params.name).absolute()
        result = subprocess.run(
            [relate, "query", "--database", ":memory:", "--mode", "jsonl",
             "--no-agent-mode", "--fetch-params", f"events=file://{source}"],
            input=IMPORT + AGGREGATE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
            text=True, encoding="utf-8", timeout=30, env={**os.environ, "DO_NOT_TRACK": "1"},
            check=True,
        )
    return [json.loads(line) for line in result.stdout.splitlines() if line]


def compare(aggregates):
    groups, calls = {}, {arm: set() for arm in ARMS}
    for row in aggregates:
        key = tuple(row[field] for field in GROUP_KEY)
        arm = row["arm"]
        groups.setdefault(key, {})[arm] = {
            field: row[field] for field in ("trace_id", "attempts", "db_reads")
        }
        calls[arm].add(key[:2])

    cases = {arm: {case for case, _ in calls[arm]} for arm in ARMS}
    missing_cases = {
        "base": sorted(cases["head"] - cases["base"]),
        "head": sorted(cases["base"] - cases["head"]),
    }
    comparisons = []
    for key, sides in sorted(groups.items()):
        base, head = (sides.get(arm) for arm in ARMS)
        attempt_delta = db_reads_delta = None
        shape_changed = False
        if base is not None and head is not None:
            status = "paired"
            attempt_delta = head["attempts"] - base["attempts"]
            if base["db_reads"] is not None and head["db_reads"] is not None:
                db_reads_delta = head["db_reads"] - base["db_reads"]
        else:
            present, missing = ARMS if base is not None else ARMS[::-1]
            status = f"{present}_only"
            shape_changed = key[:2] in calls[missing]
        comparisons.append({
            **dict(zip(GROUP_KEY, key)), "status": status, "shape_changed": shape_changed,
            "base": base, "head": head, "attempt_delta": attempt_delta,
            "db_reads_delta": db_reads_delta,
            "regression": db_reads_delta is not None and db_reads_delta > 0 and attempt_delta > 0,
        })
    return {"missing_cases": missing_cases, "groups": comparisons}


def inspect(relate, events):
    report = compare(aggregate(relate, import_rows(events)))
    regressions = []
    for group in report["groups"]:
        if group["regression"]:
            base, head = group["base"], group["head"]
            regressions.append({
                **{field: group[field] for field in GROUP_KEY},
                "base_trace_id": base["trace_id"], "head_trace_id": head["trace_id"],
                "baseAttempts": base["attempts"], "headAttempts": head["attempts"],
                "baseReads": base["db_reads"], "headReads": head["db_reads"],
            })
    return regressions


class LineageArgumentParser(argparse.ArgumentParser):
    def error(self, _):
        self.exit(2, "invalid arguments; use --help for usage\n")


def main():
    parser = LineageArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("events", nargs="?", type=Path, help="legacy sanitized JSON array")
    parser.add_argument("--base", type=Path, help="base JSONL file (requires --head)")
    parser.add_argument("--head", type=Path, help="head JSONL file (requires --base)")
    parser.add_argument("--relate", default="relate", help="Relate CLI executable (default: relate)")
    args = parser.parse_args()
    if args.events is None:
        if args.base is None or args.head is None:
            parser.error(None)
    elif args.base is not None or args.head is not None:
        parser.error(None)
    try:
        if args.events is not None:
            report = inspect(args.relate, parse_json(read_input(args.events)))
        else:
            rows = validate_rows(((arm, read_jsonl(getattr(args, arm))) for arm in ARMS))
            report = compare(aggregate(args.relate, rows))
    except InvalidInput as error:
        parser.exit(2, f"invalid trace metadata: {error}\n")
    except (OSError, subprocess.SubprocessError, ValueError, KeyError, TypeError):
        parser.exit(1, "could not run trace lineage with Relate\n")
    print(json.dumps(report, indent=2))


if __name__ == "__main__":
    main()
