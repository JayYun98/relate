# Compare query trace lineage with Relate

Compare sanitized query attempts from two runs of the same cases. Relate builds
an in-memory graph and counts attempts and reads for each case, logical tool
call, and query shape in each run. The report pairs these groups and includes
the trace IDs for follow-up. The script runs offline with no Python packages,
collector, or trace backend.

## Usage

Use Python 3 and a Relate CLI build with `--fetch-params`.
Verified on macOS arm64 with the full Relate v1.6.0 CLI. Windows is untested.

```sh
python3 examples/trace-lineage/trace_lineage.py \
  --base examples/trace-lineage/synthetic-base.jsonl \
  --head examples/trace-lineage/synthetic-head.jsonl \
  --relate relate
```

| Argument | Meaning |
| --- | --- |
| `--base PATH` | Base run JSONL file. Requires `--head`. |
| `--head PATH` | Head run JSONL file. Requires `--base`. |
| `EVENTS` | Legacy JSON array file. Use by itself in place of both run flags. |
| `--relate PATH` | Relate CLI executable. Defaults to `relate` on `PATH`. |
| `-h`, `--help` | Show usage and exit. |

## Input

Each UTF-8 JSONL line is one object. Empty files are valid. Blank lines and
duplicate JSON object keys are invalid. The file flag assigns the arm. If a
row includes `arm`, its value must match the flag (`base` or `head`).

| Field | Contract |
| --- | --- |
| `case`, `tool_call` | Opaque labels stable across arms. Use 1–64 ASCII letters, digits, periods, underscores, or hyphens. |
| `query_shape` | An agreed shape label. Use the same characters as above, with lowercase letters only. |
| `trace_id`, `span_id` | Exactly 32 and 16 lowercase hex digits, respectively. Neither ID can be all zeros. Each case has one distinct trace per arm. Span IDs must be unique within each trace. |
| `attempt` | Integer from 1 through 10¹², unique within each trace and logical tool call, even if the query shape changes. |
| `db_reads` | Integer from 0 through 10¹². Omit it or use `null` when the counter is unknown. |

Files are limited to 4 MiB each and 5,000 rows total. Provide metadata only.
The script discards other keys and passes validated rows through an owner-only
temporary JSON file. Relate receives the file path in `--fetch-params` and
runs with `DO_NOT_TRACK=1`. The script removes the temporary file when the
command finishes. It does not ingest OTLP or export trace events.

## Report

The command writes one JSON object. `missing_cases.base` lists cases found only
in head. `missing_cases.head` lists cases found only in base. Both lists are
sorted. The `groups` array is sorted by `case_id`, `tool_call`, and
`query_shape`.

Each group has a `status` of `paired`, `base_only`, or `head_only`. Each side
contains `trace_id`, `attempts`, and `db_reads`, or is `null` if absent.
A one-sided group has `shape_changed: true` if the same case and tool call
used a different shape in the other arm. Cases with no rows in either arm
do not appear.

Deltas are head minus base. `attempt_delta` requires a pair.
`db_reads_delta` also requires a known read total on both sides. If any
attempt in a group has unknown reads, the group's read total is `null`.
Unavailable deltas are `null`. A group has `regression: true` only when both
deltas are positive.

In the example, `case-a` has one regression for `lookup`: one extra attempt
and ten extra reads. `case-incomplete` has an extra attempt but an unknown
read total in head. `case-shape` produces two one-sided groups. The report
also lists one case missing from each arm.

| Exit | Meaning |
| --- | --- |
| 0 | A JSON report was written, with or without regressions. |
| 1 | Relate could not run or its output could not be read. |
| 2 | Invalid arguments or input. |

Failures write a diagnostic to stderr and no JSON to stdout. Relate has a
30-second execution timeout.

## Legacy JSON array

```sh
python3 examples/trace-lineage/trace_lineage.py examples/trace-lineage/synthetic.json
```

Supply a nonempty array with `arm` and numeric `db_reads` on every row. This
mode keeps the original JSON array output with only regressions, using
`baseAttempts`, `headAttempts`, `baseReads`, `headReads`, and both trace IDs.
The same input limits and exit codes apply.

## Tests

```sh
RELATE_TEST_BINARY=/path/to/relate python3 -B -m unittest discover -s examples/trace-lineage -v
```
