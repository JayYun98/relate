# Compare one PROFILE capture across two builds

```sh
relate query --mode jsonl --no-agent-mode 'PROFILE RETURN 1 AS n' > before.jsonl
relate query --mode jsonl --no-agent-mode 'PROFILE RETURN 1 AS n' > after.jsonl
python3 scripts/compare-profile.py before.jsonl after.jsonl
```

Use the same store, parameters and output order on both sides. Each CLI
capture must contain exactly one plan; execute any setup that emits rows
separately. A single native JSON envelope with `rows` and a profiled
`relate.plan/v1` is also supported. Capture both sides on the same surface.

The report compares serialized row values in order and exposes approved
operator counters and numeric estimates. It omits row contents, statement
text, planner details and warning messages. Operators are paired by tree
position and name; a subtree whose root changes is flagged without assigning
its measurements to a different operator. An absent measurement stays null
when its peer is present. Use exit 0 for matching rows, 1 for different
rows and 2 for an invalid or incompatible capture.
