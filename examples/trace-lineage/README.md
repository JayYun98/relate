# Query trace lineage with Relate

This example joins sanitized query-attempt data by benchmark case, logical tool
call and query shape. Given two arms, it finds calls with more attempts **and**
more node reads, then returns the two trace IDs for lookup in a trace backend.
It does not ingest OTLP or require a Collector or Tempo.

```sh
python3 examples/trace-lineage/trace_lineage.py examples/trace-lineage/synthetic.json --relate relate
```

The synthetic case `case-a` matches: the `lookup` call went from one attempt
and 10 total reads to two attempts and 20 reads. Another call with the same
query shape does not count towards that pair. `case-b` has more reads but no
extra attempts, so it does not match.

Input is a small JSON array of synthetic or already sanitized events. Use an
opaque case ID and logical tool call ID stable across arms, one trace per arm
and case, unique native span IDs within each trace, a positive attempt ordinal
per logical call within the trace, an agreed query-shape key, and a
nonnegative read counter. No external writes occur. The example uses an
in-memory graph and does not read raw trace payloads or export events.
