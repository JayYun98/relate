//! The WHERE-bearing plain LIMIT cap (LABS-853): a MATCH-level WHERE no
//! longer disarms the LIMIT pull-in — the clause's filter policy gates
//! the cap's count, so the walk halts once `SKIP+LIMIT` passing rows have
//! been counted and never builds the rider rows the projection would
//! drop. Every test's answer oracle is the eager differential (the same
//! query without the LIMIT, whose truncation prefix is the LIMIT run's
//! answer by the plain cap's contract), and the payload observable is the
//! neighbor-walk counter: an eager build walks every pattern hop, a
//! capped build stops at the hop whose row filled the cap.

use super::test_support::{column, exec_cypher, hub_out, hub_ts_out, int_cell};
use super::*;
use crate::eval::take_candidate_passes;

/// The LIMIT run's answer equals the eager run's truncation prefix —
/// rows and columns both, the byte-identical contract.
fn assert_prefix(limited: &QueryResult, full: &QueryResult, keep: usize) {
    assert_eq!(limited.columns, full.columns);
    assert_eq!(
        limited.rows.as_slice(),
        &full.rows[..keep],
        "LIMIT run must equal the eager prefix"
    );
}

/// The seam shape (LABS-853): a WHERE between MATCH and RETURN used to
/// disarm the plain limit cap, so the walk enumerated every hop and built
/// a rider row for each; the gated count re-arms it — the walk stops once
/// five WHERE-passing rows are counted.
#[test]
fn plain_limit_with_match_where_stops_the_walk() {
    let g = hub_out(80);
    take_neighbor_walks();
    let limited = exec_cypher(
        &g,
        "MATCH (a:A {id: 0})-[:E]->(b:B) WHERE b.k >= 70 RETURN b.k AS k LIMIT 5",
    );
    let walks = take_neighbor_walks();
    let full = exec_cypher(
        &g,
        "MATCH (a:A {id: 0})-[:E]->(b:B) WHERE b.k >= 70 RETURN b.k AS k",
    );
    assert_eq!(full.rows.len(), 10);
    assert_prefix(&limited, &full, 5);
    // The walk's deterministic order runs k-descending here (the stored
    // typed-chunk order, the same order the ordered cap rides), so the
    // five passing rows are the first five hops — the eager build pays 80.
    assert_eq!(walks, 5, "walks={walks}");
}

/// The seam's own shape (LABS-853): most enumerated rows fail the WHERE,
/// and the cap counts only the passing ones — the walk walks past the
/// failures without counting (or storing) them and halts on the row that
/// fills the cap.
#[test]
fn plain_limit_with_sparse_where_counts_only_passing_rows() {
    let g = hub_out(80);
    take_neighbor_walks();
    let limited = exec_cypher(
        &g,
        "MATCH (a:A {id: 0})-[:E]->(b:B) WHERE b.k % 10 = 0 RETURN b.k AS k LIMIT 3",
    );
    let walks = take_neighbor_walks();
    let full = exec_cypher(
        &g,
        "MATCH (a:A {id: 0})-[:E]->(b:B) WHERE b.k % 10 = 0 RETURN b.k AS k",
    );
    assert_eq!(full.rows.len(), 8);
    assert_prefix(&limited, &full, 3);
    // k-descending enumeration: the three passing rows (k = 70, 60, 50)
    // sit at hops 10, 20, 30 — ten failing hops ride between every
    // counted pair, none of them counted, none of them stored.
    assert_eq!(walks, 30, "walks={walks}");
}

/// SKIP+LIMIT pages the same slice the eager build's truncation keeps,
/// stopping at the (SKIP+LIMIT)-th passing row.
#[test]
fn skip_limit_with_match_where_pages_the_eager_slice() {
    let g = hub_out(80);
    take_neighbor_walks();
    let page = exec_cypher(
        &g,
        "MATCH (a:A {id: 0})-[:E]->(b:B) WHERE b.k >= 70 RETURN b.k AS k SKIP 3 LIMIT 4",
    );
    let walks = take_neighbor_walks();
    let full = exec_cypher(
        &g,
        "MATCH (a:A {id: 0})-[:E]->(b:B) WHERE b.k >= 70 RETURN b.k AS k",
    );
    assert_eq!(page.rows.as_slice(), &full.rows[3..7]);
    // k-descending order: the seven counted rows are the first seven hops.
    assert_eq!(walks, 7, "walks={walks}");
}

/// The gate evaluates the WHERE against each drive row's own bindings: a
/// second MATCH feeding rows with different thresholds gets its own
/// verdicts, and the shared cap counts across the drive rows exactly the
/// rows the eager concatenation would keep.
#[test]
fn where_gate_reads_each_drive_row() {
    let g = hub_out(80);
    g.begin_write().unwrap();
    for k in [68, 74] {
        g.create_node(
            vec!["X".into()],
            BTreeMap::from([("k".into(), Value::Int(k))]),
        )
        .unwrap();
    }
    g.commit_write();
    take_neighbor_walks();
    let limited = exec_cypher(
        &g,
        "MATCH (x:X) MATCH (a:A {id: 0})-[:E]->(b:B) WHERE b.k > x.k \
             RETURN x.k AS xk, b.k AS k LIMIT 3",
    );
    let walks = take_neighbor_walks();
    let full = exec_cypher(
        &g,
        "MATCH (x:X) MATCH (a:A {id: 0})-[:E]->(b:B) WHERE b.k > x.k \
             RETURN x.k AS xk, b.k AS k",
    );
    assert_prefix(&limited, &full, 3);
    // The first drive row (x.k = 68) alone fills the cap: k-descending
    // enumeration offers 79, 78, 77 — three passing rows in three hops,
    // and the second drive row's walk never starts.
    assert_eq!(walks, 3, "walks={walks}");
    assert_eq!(
        column(&limited, "xk", int_cell)
            .into_iter()
            .zip(column(&limited, "k", int_cell))
            .collect::<Vec<_>>(),
        vec![(68, 79), (68, 78), (68, 77)]
    );
}

/// A GPM-shape pattern (an inline element predicate routes the one-path
/// match through the GPM engine) under a clause WHERE rides the same
/// gated cap: the GPM `Cap` arm counts through the same tail step.
#[test]
fn gpm_path_with_match_where_stops_the_walk() {
    let g = hub_out(80);
    take_neighbor_walks();
    let limited = exec_cypher(
        &g,
        "MATCH (a:A {id: 0})-[:E]->(b:B WHERE b.k <> -1) WHERE b.k >= 70 \
             RETURN b.k AS k LIMIT 5",
    );
    let walks = take_neighbor_walks();
    let full = exec_cypher(
        &g,
        "MATCH (a:A {id: 0})-[:E]->(b:B WHERE b.k <> -1) WHERE b.k >= 70 \
             RETURN b.k AS k",
    );
    assert_prefix(&limited, &full, 5);
    // The capped build stops instead of walking all 80 hops (the eager
    // build's count) — the halt is the payload deferral.
    assert!(walks < 80, "the capped walk must stop early, walks={walks}");
}

/// The ordered cap declines a predicate on the destination node (its
/// walk-order-equals-sort-order contract keeps its own arming, ADR-0035):
/// the walk enumerates every hop and the projection truncates.
#[test]
fn ordered_limit_with_destination_where_still_walks_all() {
    let g = hub_ts_out(80);
    take_neighbor_walks();
    let limited = exec_cypher(
        &g,
        "MATCH (a:A {id: 0})-[t:E]->(b) WHERE b.k >= 70 \
             RETURN t.ts AS ts ORDER BY t.ts DESC LIMIT 5",
    );
    let walks = take_neighbor_walks();
    let full = exec_cypher(
        &g,
        "MATCH (a:A {id: 0})-[t:E]->(b) WHERE b.k >= 70 \
             RETURN t.ts AS ts ORDER BY t.ts DESC",
    );
    assert_eq!(full.rows.len(), 10);
    assert_prefix(&limited, &full, 5);
    assert_eq!(walks, 80, "destination filters require a full walk");
}

/// A `WHERE` on the clause after the MATCH (a `WITH … WHERE`) still
/// declines the plain cap: that filter runs on the projected row, after
/// the count's currency — only the MATCH's own WHERE rides the gate.
#[test]
fn with_where_after_match_still_walks_all() {
    let g = hub_out(80);
    take_neighbor_walks();
    let limited = exec_cypher(
        &g,
        "MATCH (a:A {id: 0})-[:E]->(b:B) WITH b.k AS k WHERE k >= 70 RETURN k LIMIT 5",
    );
    let walks = take_neighbor_walks();
    let full = exec_cypher(
        &g,
        "MATCH (a:A {id: 0})-[:E]->(b:B) WITH b.k AS k WHERE k >= 70 RETURN k",
    );
    assert_prefix(&limited, &full, 5);
    assert_eq!(walks, 80, "a following WITH's WHERE still declines");
}

/// The clause filter runs once per offered row (LABS-853): the plain cap
/// rides a filter-only reduce in the walk's sink, so neither the cap's
/// count nor the clause post-filter re-evaluates a row the sink already
/// judged. The walk's residual pushdown drops the failing hops before
/// the sink, so the three offered rows are the three kept ones — one
/// evaluation each (a gate re-running the filter beside the post-filter
/// would count six).
#[test]
fn match_where_runs_once_per_offered_row() {
    let g = hub_out(80);
    take_neighbor_walks();
    take_candidate_passes();
    let limited = exec_cypher(
        &g,
        "MATCH (a:A {id: 0})-[:E]->(b:B) WHERE b.k % 10 = 0 RETURN b.k AS k LIMIT 3",
    );
    let walks = take_neighbor_walks();
    let evaluations = take_candidate_passes();
    assert_eq!(limited.rows.len(), 3);
    assert_eq!(walks, 30, "walks={walks}");
    assert_eq!(evaluations, 3, "evaluations={evaluations}");
}

#[test]
fn timestamp_cursor_profiles_both_ends_of_a_restored_feed() {
    use super::test_support::{profiled, served};
    use crate::graph::Graph;
    use crate::metrics::KernelRung;
    use relate_core::{Node, PropertyMap, Relationship};

    let g = Graph::default();
    let props =
        |name: &str, i| PropertyMap::share(BTreeMap::from([(name.to_owned(), Value::Int(i))]));
    g.load_checkpoint_node(Node::new(0, vec!["User".into()].into(), props("uid", 7)))
        .unwrap();
    for base in (0..100_000).step_by(1000) {
        let page = base + 1..=base + 1000;
        let nodes: Vec<_> = page
            .clone()
            .map(|i| Node::new(i, vec!["Entry".into()].into(), props("i", i)))
            .collect();
        let rels: Vec<_> = page
            .map(|i| Relationship::new(i, 0, i, "POSTED".into(), props("ts", i)))
            .collect();
        g.load_checkpoint_nodes(&nodes).unwrap();
        g.load_checkpoint_rels(&rels).unwrap();
    }
    g.set_commit_ts(1);
    g.finish_restore();
    g.rebuild_indexes();

    for (predicate, top) in [
        ("", 100000),
        ("WHERE r.ts < 100000", 99999),
        ("WHERE r.ts < 10", 9),
    ] {
        let query = format!("MATCH (u:User {{uid:7}})-[r:POSTED]->(e) {predicate} RETURN r.ts AS ts ORDER BY r.ts DESC LIMIT 5");
        let result = exec_cypher(&g, &query);
        assert_eq!(
            column(&result, "ts", int_cell),
            (top - 4..=top).rev().collect::<Vec<_>>()
        );
        let records = profiled(&g, &query);
        let expand = served(&records);
        assert_eq!(expand.kernel, Some(KernelRung::Walker));
        assert_eq!(expand.reads.node_reads, 1);
        assert_eq!(expand.reads.neighbor_walks, 5, "{query}");
    }
}

#[test]
fn timestamp_cursor_merges_ties_and_counts_after_visibility() {
    use super::test_support::{exec_autocommit, profiled_params, served, try_exec_cypher_params};
    let g = hub_ts_out(80);
    g.gc_versions();
    exec_autocommit(
        &g,
        "MATCH (a:A) CREATE (a)-[:E {ts:7}]->(:B {k:100}), (a)-[:E {ts:7}]->(:B {k:101})",
    )
    .unwrap();
    exec_autocommit(&g, "MATCH (:A)-[r:E]->(b) WHERE b.k IN [6,8,100] DELETE r").unwrap();
    let params = BTreeMap::from([("cut".into(), Value::Int(7))]);
    for (predicate, keys) in [
        ("r.ts <= $cut", vec![101, 7, 5, 4]),
        ("$cut >= r.ts", vec![101, 7, 5, 4]),
        ("9 > r.ts", vec![101, 7, 5, 4]),
        ("r.ts < $cut", vec![5, 4, 3, 2]),
        ("r.ts < 2", vec![1, 0]),
        ("r.ts < 0", vec![]),
    ] {
        let q = format!("MATCH (a:A {{id:0}})-[r:E]->(b) WHERE {predicate} RETURN r.ts AS ts, b.k AS k ORDER BY ts DESC");
        let run = |q: &str| try_exec_cypher_params(&g, q, &params).unwrap();
        let full = run(&q);
        let page = format!("{q} SKIP 1 LIMIT 3");
        let result = run(&page);
        assert_eq!(
            column(&full, "k", int_cell)
                .into_iter()
                .take(4)
                .collect::<Vec<_>>(),
            keys,
            "{q}"
        );
        assert_eq!(
            result.rows,
            full.rows
                .iter()
                .skip(1)
                .take(3)
                .cloned()
                .collect::<Vec<_>>()
        );
        assert_eq!(
            served(&profiled_params(&g, &page, &params))
                .reads
                .neighbor_walks,
            keys.len() as u64,
            "{q}"
        );
    }
}

#[test]
fn timestamp_cursor_declines_unsafe_filters_projections_and_views() {
    use super::test_support::{
        exec_autocommit, exec_cypher_on, exec_write, try_exec_cypher, write_scratch,
    };
    let g = hub_ts_out(40);
    let prefix = "MATCH (a:A {id:0})-[r:E]->(b) WHERE r.ts < 20";
    let q = format!("{prefix} RETURN r.ts AS ts ORDER BY ts DESC LIMIT 2");
    for query in [
        format!("{prefix} AND 1 / b.k > 0 RETURN r.ts ORDER BY r.ts DESC LIMIT 1"),
        format!("{prefix} RETURN 1 / b.k AS v ORDER BY r.ts DESC LIMIT 1"),
    ] {
        assert!(try_exec_cypher(&g, &query).is_err(), "{query}");
    }
    let scratch = write_scratch(&g);
    exec_write(&g, &scratch, "MATCH (:A)-[r:E]->(:B {k:19}) SET r.ts = 0").unwrap();
    assert_eq!(
        column(&exec_write(&g, &scratch, &q).unwrap(), "ts", int_cell),
        [18, 17]
    );
    let pin = g.pin_now().unwrap();
    exec_autocommit(&g, "MATCH (:A)-[r:E]->(:B {k:19}) SET r.ts = 0.5").unwrap();
    let old = crate::overlay::ExecGraph::read_at(&g, pin.ts());
    assert_eq!(column(&exec_cypher_on(&old, &q), "ts", int_cell), [19, 18]);
    assert_eq!(column(&exec_cypher(&g, &q), "ts", int_cell), [18, 17]);
    exec_autocommit(&g, "MATCH (:A)-[r:E]->(:B {k:19}) SET r.ts = 19.5").unwrap();
    g.gc_versions();
    assert_eq!(exec_cypher(&g, &q).rows[0][0], Value::Float(19.5));
}

#[test]
fn timestamp_cursor_incoming_and_duplicate_anchors() {
    use super::test_support::{exec_autocommit, profiled, served};
    let g = crate::graph::Graph::default();
    exec_autocommit(
        &g,
        "CREATE ()-[:E {ts:1}]->(a:A {id:0}), ()-[:E {ts:5}]->(a), ()-[:E {ts:10}]->(a)",
    )
    .unwrap();
    let q = "MATCH (a:A {id:0})<-[r:E]-(b) WHERE r.ts < 10 RETURN r.ts AS ts ORDER BY r.ts DESC LIMIT 1";
    assert_eq!(column(&exec_cypher(&g, q), "ts", int_cell), [5]);
    assert_eq!(served(&profiled(&g, q)).reads.neighbor_walks, 1);
    exec_autocommit(&g, "CREATE ()-[:E {ts:9}]->(:A {id:0})").unwrap();
    assert_eq!(column(&exec_cypher(&g, q), "ts", int_cell), [9]);
}
