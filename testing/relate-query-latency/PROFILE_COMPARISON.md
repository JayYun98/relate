# Compare one PROFILE capture across two builds

```sh
relate query --mode jsonl --no-agent-mode 'PROFILE RETURN 1 AS n' > before.jsonl
relate query --mode jsonl --no-agent-mode 'PROFILE RETURN 1 AS n' > after.jsonl
python3 scripts/compare-profile.py before.jsonl after.jsonl
```

Use the same store, parameters and output order on both sides. Capture the
complete output of one successful `PROFILE` statement, with setup output
kept out of the capture. For CLI JSONL, the plan follows the rows and an
optional `--timings` line follows the plan. Columns named `timings`,
`planCache`, or `plan` in the row data are compared normally. Capped output
is rejected because it cannot establish full equality.

A single JSON envelope with `rows` and a profiled plan is also supported,
including CLI `--mode envelope` and native `relate.plan/v1`. Capture both
sides on the same surface.

The report compares serialized row values in order and exposes approved
operator counters and numeric estimates. It omits row contents, statement
text, planner details and warning messages. Operators are paired by tree
position and name; a subtree whose root changes is flagged without assigning
its measurements to a different operator. An absent measurement stays null
when its peer is present. Use exit 0 for matching rows, 1 for different
rows and 2 for an invalid or incompatible capture.
