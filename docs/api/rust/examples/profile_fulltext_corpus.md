# PROFILE fulltext corpus example

The [native integration example](../../../../relate/relate/tests/integration/fulltext_corpus_cache.rs)
runs against an in-memory store. Run it from the workspace root:

```sh
cargo test -p relate --test integration fulltext_corpus_cache::profile_reports_fulltext_corpus_outcomes_without_changing_results -- --exact
```

It profiles a fulltext `SEARCH` and `db.index.fulltext.queryNodes`. The
first search reports a cold build. Repeating it or changing a property
outside the index reports a hit. Changing an indexed property reports a
rebuild on the next reader that needs the new snapshot. A plain query
still warms the same cache and returns the same rows, order, and scores
as the profiled form at the same snapshot.

## Reading the counters

An operator can acquire several corpora. The counters count each
acquisition. `ClauseMetrics::fulltext_corpus` records the same group as
`actual.fulltext_corpus` in `relate.plan/v1`:

| JSON field | Neo4j plan arg | Meaning |
| --- | --- | --- |
| `hits` | `FulltextCorpusHits` | Reuses of an exact graph cache entry. |
| `cold_builds` | `FulltextCorpusColdBuilds` | Completed first builds into empty graph cache slots, including after reopen or eviction. |
| `rebuilds` | `FulltextCorpusRebuilds` | Completed replacements of graph cache entries after a visible change that affects the index. |
| `statement_hits` | `FulltextCorpusStatementHits` | Reuses from the statement's own memo when the graph cache cannot serve the view. |
| `statement_builds` | `FulltextCorpusStatementBuilds` | Completed builds outside the graph cache, whether the statement's memo retains them or not. |
| `documents` | `FulltextCorpusDocuments` | Population entries processed by completed builds, including entries with no indexed tokens. A hit adds zero. |
| `enumerate_ms` | `FulltextCorpusEnumerateNs` | Wall time to enumerate the indexed population. |
| `read_tokenize_ms` | `FulltextCorpusReadTokenizeNs` | Wall time for chunk work, including property reads when needed, tokenization, chunk postings, and worker coordination. |
| `assemble_ms` | `FulltextCorpusAssembleNs` | Wall time to merge the chunk results into the final corpus. |

Rust and Neo4j plan args use nanoseconds. The plan/v1 document uses
milliseconds. The build caller measures each phase once, from start to
finish, including any wait for its parallel chunks. The phase totals sum
elapsed intervals across completed builds. They do not sum the times of
individual workers within a build and may overlap if separate builds run
concurrently. Cache locking, document ID projection, publishing the
cache entry, ranking, and result generation are outside these phases.

A present group with one hit and zero builds records cache reuse. An
absent wire group means **unknown**: EXPLAIN and plain queries do not
collect it, an older producer may not support it, or the operator did
not acquire a corpus. The native Rust counters default to zero on
profiled operators without the group; check `FulltextCorpusCounters::ran()`
before interpreting the zeros.
