### Fixed

- `MERGE` now applies every repeated `ON CREATE SET` / `ON MATCH SET`
  clause in written order; before, only the last clause of a repeated
  kind applied and the earlier clauses' assignments were silently
  dropped (`MERGE (n:N {k: 1}) ON CREATE SET n.a = 1 ON CREATE SET
  n.b = 2` left `a` unset)
