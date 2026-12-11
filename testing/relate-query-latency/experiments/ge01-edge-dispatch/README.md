# GE-01: dispatch one batch span per worker

This experiment has two independent parts: the native Relate CLI reproduces the current worker skew; a standalone scheduler probe compares three ways to execute the same two-hop count. This branch does not change the Relate runtime.

## Reproduce the scheduler measurement

Requires Rust (measured with 1.97.1 on arm64 macOS) and Python 3. From this directory:

```sh
scratch=$(mktemp -d)
rustc --edition 2021 -C opt-level=3 -D warnings edge_dispatch_probe.rs \
  -o "$scratch/edge_dispatch_probe"
"$scratch/edge_dispatch_probe" trace > "$scratch/trace.jsonl"
for i in 0 1 2; do
  "$scratch/edge_dispatch_probe" timing 151 "$i" > "$scratch/run-$i.jsonl" || exit
done
python3 summarize.py "$scratch/run-0.jsonl" "$scratch/run-1.jsonl" "$scratch/run-2.jsonl"
```

| Input | Default | Meaning |
| --- | --- | --- |
| `trace` | — | Validate the full relationship-pair multiset against an independent join. Emit counters for 1, 2, 4 and 8 workers. |
| `timing [rounds] [run-id]` | `151 0` | Measure four workers with no path capture. `rounds` is the per-arm sample count after 21 warmup rounds; `run-id` rotates fixture and arm order. The gate script expects 151 rounds in each of three runs. |

- **Row:** Split starting-row groups across lanes. One large start remains one lane's job and copies its full first-hop ID list.
- **Edge:** Keep 1,024-ID batches; send one work command and receive one recycled buffer per batch.
- **Span:** For a maximum start degree above 1,024, send one range of existing batches to each nonempty lane; each lane reuses one 8 KiB buffer. Otherwise run the same dispatch as Row.

All arms walk the same immutable snapshot and use the same reader and count. The timed region includes dispatch, scratch allocation, ID copying, traversal, and result collection. It excludes thread startup, fixture generation, oracle work, and output. See [the measured p95 data](summary.json). The gate is ≥25% p95 reduction on both hubs and ≤5% regression on all four controls, for pooled samples and at least two of three runs per fixture.

## Reproduce the native Relate diagnosis

The native diagnosis was taken on Relate v1.6.1 source `f5c14bf48fc6fdbe7846458300b3adcd8427caf6`. It uses four requested query threads and fresh in-memory graphs. From this directory inside the fork:

```sh
here=$PWD
repo=$(git rev-parse --show-toplevel)
scratch=$(mktemp -d)
src="$scratch/relate-ge01-f5c14bf4"
export CARGO_TARGET_DIR="$scratch/target"
mkdir "$src"
git -C "$repo" archive f5c14bf48fc6fdbe7846458300b3adcd8427caf6 | tar -xf - -C "$src"
(
  cd "$src"
  cargo build --release --locked -p relate-cli --no-default-features --features minimal --bin relate
)
python3 "$here/engine_profile.py" "$CARGO_TARGET_DIR/release/relate" profile \
  --cases hub balanced large_hub large_balanced --threads 4 > "$scratch/profile.jsonl"
python3 "$here/instrument_engine.py" "$src"
(
  cd "$src"
  cargo build --release --locked -p relate-cli --no-default-features --features minimal --bin relate
)
python3 "$here/engine_profile.py" "$CARGO_TARGET_DIR/release/relate" trace \
  --cases hub balanced large_hub large_balanced --threads 4 > "$scratch/workers.jsonl"
```

The CLI runner uses `DO_NOT_TRACK=1` and sets `RELATE_QUERY_THREADS` from `--threads`. The instrumenter modifies only the temporary export and adds counters enabled by `GE01_TRACE=1`. Use the diagnostic binary to count work per worker. The native measurements do not include an engine with the Span policy. The probe does not model mixed degrees with many active seeds, variable downstream work, concurrent store activity, snapshot locks, or query-worker startup.
