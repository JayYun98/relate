# Shortest-path queries

Relate serves `shortestPath(...)`, `allShortestPaths(...)`, and GQL `ANY SHORTEST` / `ALL SHORTEST` / `SHORTEST k` patterns through its layered BFS route (`KernelRung::ShortestRoute`, ADR-0186 / ADR-0814).

## Find the cheapest loopless routes

Use `apoc.algo.kShortestPaths` to rank routes by total weight. `SHORTEST k`
ranks by hop count. For example, the direct road below costs 12, but the
two cheapest routes cost 2 and 3.

```cypher
CREATE (a:A)-[:ROAD {w:12}]->(t:T),
       (a)-[:ROAD {w:1}]->(:X)-[:ROAD {w:1}]->(t),
       (a)-[:ROAD {w:1}]->(:X)-[:ROAD {w:1}]->(:X)-[:ROAD {w:1}]->(t);
MATCH (a:A),(t:T)
CALL apoc.algo.kShortestPaths(a,t,'ROAD>','w',2)
YIELD path,weight RETURN length(path) AS hops,weight;
```

The result is `(hops, weight) = (2, 2.0), (3, 3.0)`. Each path visits
each node at most once. Parallel relationships give distinct routes.
Overlapping filters do not duplicate a route.

```cypher
CALL apoc.algo.kShortestPaths(startNode, endNode, relTypesAndDirections,
                              weightPropertyName, k [, defaultWeight])
YIELD path, weight
```

- Pass two nodes and an integer `k` from 1 to 64. The read procedure returns
  up to `k` rows per pair. Null or unreachable endpoints give no rows. Equal
  endpoints give one zero-hop path of weight 0.0.
- Use `'ROAD>'` for outgoing, `'<ROAD'` for incoming, `'ROAD'` for either
  direction, or `''` for all relationships. Combine filters with `|`.
- Weights must be finite, nonnegative integers or floats. Missing or null
  properties skip the relationship unless you supply a default weight.
  As in `apoc.algo.dijkstra`, a null or NaN default means skip. A default
  never replaces an invalid property.
- The procedure checks matching non-self edges reachable from the source
  without passing through the target, even for `k = 1`. A negative, nonnumeric,
  or nonfinite weight or an overflowing sum raises an argument error.
- Weights accumulate as floats in traversal order. Ties follow discovery
  order. Dijkstra settles equal costs by node ID and keeps the first equal
  route to a node. Alternative searches branch from source to target.
  Ties can change if IDs or adjacency order change.

Yen's algorithm searches for alternatives at each hop of the previous
answer. It keeps only enough candidates to fill the remaining slots.
Long paths can still require many searches. Set `k` to the number of
routes you need. A later `LIMIT` does not reduce the procedure's work.

## All-pairs and many-target queries: use the single-`MATCH` fan spelling

When computing shortest paths from a set of source nodes to all reachable targets within `k` hops, write a **single `MATCH` clause** so the engine runs one streaming BFS fan per source node:

```cypher
MATCH path = shortestPath((p:Prompt)-[*1..3]-(n))
WHERE n <> p
RETURN p.id AS src, n.id AS dst, length(path) AS hops
```

Avoid splitting the endpoints into a Cartesian cross-product followed by a second `MATCH`:

```cypher
-- Expensive: builds |Prompt| × |V| candidate pairs (and emits a no-anchor warning)
MATCH (p:Prompt), (n)
WHERE n <> p
MATCH path = shortestPath((p)-[*1..3]-(n))
RETURN p.id AS src, n.id AS dst, length(path) AS hops
```

### Why the spelling matters

| Spelling | Execution shape | Work |
| --- | --- | --- |
| Single-`MATCH` fan (`MATCH path = shortestPath((p:Prompt)-[*1..k]-(n)) WHERE n <> p`) | One BFS fan per source (`p:Prompt`), streaming each discovered layer directly to the consumer | `O(\|sources\|)` BFS sweeps; `NodeReads == \|sources\|` |
| Cross-product then pair (`MATCH (p:Prompt), (n) ... MATCH path = shortestPath((p)-[*1..k]-(n))`) | Cartesian pair enumeration (emits `the MATCH patterns share no join anchor` warning) followed by per-pair resolution unless cross-clause fusion applies (ADR-0833) | Up to `O(\|sources\| × \|targets\|)` pairs |

### Verifying the route with `PROFILE`

Run `PROFILE` on the query to confirm the fan route served it:

```cypher
PROFILE MATCH path = shortestPath((p:Prompt)-[*1..3]-(n))
WHERE n <> p
RETURN path
```

In the `PROFILE` plan, check that the `Expand` operator reports:
- `KernelRung`: `shortest-route`
- `NodeReads`: equal to the number of source nodes (`:Prompt`), not `|sources| × |targets|`.

For runnable Rust code that verifies both answer parity and the `PROFILE` route, see the [shortest-path fan example](../api/rust/examples/shortest_path_fan.md) (`cargo run -p relate --example shortest_path_fan`).

## Pre-selection vs post-selection `WHERE` with `SHORTEST`

Under ISO GQL and Cypher 25 semantics, **where** you place `WHERE` determines whether it filters candidate paths *before* or *after* `SHORTEST` picks the winning path(s):

- **Clause-level `WHERE` (outside the parenthesized path pattern) is post-selection.**
  `SHORTEST 1` first selects the shortest path between `(s)` and `(e)`, and *then* applies the `WHERE` filter to that chosen path. On a 6-node ring where the shortest path from `n0` to `n4` has length 4, an outer `WHERE length(p) > 6` rejects that length-4 path and returns **0 rows**:

  ```cypher
  -- Post-selection: selects length-4 path first, then filters it out -> 0 rows
  MATCH REPEATABLE ELEMENTS p = SHORTEST 1 (s:N {id: 0})-[:NEXT]->{1,100}(e:N {id: 4})
  WHERE length(p) > 6
  RETURN length(p)
  ```

- **Parenthesized path-pattern `WHERE` (inside `((...) WHERE ...)`) is pre-selection.**
  Place the path predicate *inside* a parenthesized path pattern over the group variable (`r`) so `SHORTEST 1` only considers paths that satisfy the predicate — matching `min(length(p))` over the unfiltered pattern:

  ```cypher
  -- Pre-selection: filters candidate paths before SHORTEST 1 selects -> 10 (or 16 for >= 16)
  MATCH REPEATABLE ELEMENTS p = SHORTEST 1 (
    (s:N {id: 0})-[r:NEXT]->{1,100}(e:N {id: 4})
    WHERE size(r) > 6
  )
  RETURN length(p)
  ```

Use the inner parenthesized `WHERE` whenever you want the shortest path *among paths satisfying a predicate* (e.g. a minimum length, weight `reduce(...)`, or edge-property constraint).

