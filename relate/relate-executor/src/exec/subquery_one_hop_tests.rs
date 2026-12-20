//! Degree and indexed expansion tests for correlated one-hop `COUNT { ... }`.

use relate_core::{NodeId, Result, Value};

use super::test_support::{
    exec_autocommit, profiled_memos, try_exec_cypher_on, write_scratch, Builder,
};
use crate::graph::Graph;
use crate::overlay::ExecGraph;

fn build_degree_fixture(extra: impl FnOnce(&Builder, NodeId, NodeId)) -> Graph {
    let b = Builder::new();
    let n0 = b.node("n0", &["N"]);
    let n1 = b.node("n1", &["N"]);
    let n2 = b.node("n2", &["N"]);
    let n3 = b.node("n3", &["N"]);
    b.rel(n0, n1, "E", &[]);
    b.rel(n0, n2, "E", &[]);
    b.rel(n1, n2, "E", &[]);
    b.rel(n0, n3, "F", &[]);
    extra(&b, n0, n1);
    b.done()
}

fn degree_fixture_base() -> Graph {
    build_degree_fixture(|_, _, _| {})
}

fn degree_fixture_with_self_loop() -> Graph {
    build_degree_fixture(|b, _, n1| {
        b.rel(n1, n1, "E", &[]);
    })
}

fn degree_fixture_with_hetero_target() -> Graph {
    build_degree_fixture(|b, n0, _| {
        let m = b.node("m", &["M"]);
        b.rel(n0, m, "E", &[]);
    })
}

fn run_cypher_on(view: &ExecGraph<'_>, cypher: &str) -> Result<Vec<Vec<Value>>> {
    Ok(try_exec_cypher_on(view, cypher)?.rows)
}

#[test]
fn one_hop_count_subquery_engages_o1_degree_and_matches_overlay_parity() {
    let g = degree_fixture_base();
    let read_view = ExecGraph::read(&g);

    // Every one-hop bound-anchor COUNT shape (including OPTIONAL MATCH rewrite)
    // must match the write-view fallback AND take zero nested clause passes.
    for cypher in [
        "MATCH (n:N) RETURN n.id AS id, COUNT { MATCH (n)-[r:E]->() } AS d ORDER BY id",
        "MATCH (n:N) RETURN n.id AS id, COUNT { MATCH (n)<-[r:E]-() } AS d ORDER BY id",
        "MATCH (n:N) RETURN n.id AS id, COUNT { MATCH ()-[r:E]->(n) } AS d ORDER BY id",
        "MATCH (n:N) RETURN n.id AS id, COUNT { MATCH (n)-[r:E]-() } AS d ORDER BY id",
        "MATCH (n:N) RETURN n.id AS id, COUNT { MATCH (n)-[r:E|F]->() } AS d ORDER BY id",
        "MATCH (n:N) RETURN n.id AS id, COUNT { MATCH (n)-[r:E]->(:N) } AS d ORDER BY id",
        "MATCH (n:N) RETURN n.id AS id, COUNT { MATCH (n)-[r:MISSING]->() } AS d ORDER BY id",
        "MATCH (n:N) RETURN n.id AS id, COUNT { MATCH (n)-[r:E]->() RETURN r } AS d ORDER BY id",
        "MATCH (n:N) OPTIONAL MATCH (n)-[r:E]->() WITH n, count(r) AS d RETURN d AS out_degree, count(*) AS nodes ORDER BY out_degree",
    ] {
        let fast = run_cypher_on(&read_view, cypher).expect(cypher);
        assert_eq!(
            read_view.nested_evals().count(),
            0,
            "expected O(1) CSR degree fast path to avoid nested clause passes for: {cypher}"
        );
        // Force fallback by executing with a non-empty scratch mutation on an unrelated node.
        let scratch_dirty = write_scratch(&g);
        let dirty_view = ExecGraph::write(&g, &scratch_dirty);
        let _ = run_cypher_on(&dirty_view, "CREATE (:Unrelated)").expect("CREATE (:Unrelated)");
        let fallback = run_cypher_on(&dirty_view, cypher).expect(cypher);
        assert_eq!(fast, fallback, "parity mismatch for: {cypher}");
    }
}

#[test]
fn one_hop_count_subquery_declines_undirected_self_loop() {
    let g = degree_fixture_with_self_loop();
    let view = ExecGraph::read(&g);
    let cypher = "MATCH (n:N {id: 'n1'}) RETURN COUNT { MATCH (n)-[r:E]-() } AS d";
    let undir = run_cypher_on(&view, cypher).expect(cypher);
    // n1 has: (n0)->(n1), (n1)->(n2), and self-loop (n1)->(n1) => 3 distinct relationships.
    assert_eq!(undir, vec![vec![Value::Int(3)]]);
    assert!(
        view.nested_evals().count() > 0,
        "undirected hop with self-loops must decline to general walk"
    );
}

#[test]
fn one_hop_count_subquery_declines_heterogeneous_target_labels() {
    let g = degree_fixture_with_hetero_target();
    let view = ExecGraph::read(&g);
    let cypher = "MATCH (n:N {id: 'n0'}) RETURN COUNT { MATCH (n)-[r:E]->(:N) } AS d";
    let hetero = run_cypher_on(&view, cypher).expect(cypher);
    assert_eq!(hetero, vec![vec![Value::Int(2)]]);
    assert!(
        view.nested_evals().count() > 0,
        "heterogeneous target labels must decline to general walk"
    );
}

#[test]
fn one_hop_count_subquery_returns_zero_for_null_anchor() {
    let g = degree_fixture_base();
    let view = ExecGraph::read(&g);
    let cypher = "OPTIONAL MATCH (n:NoSuchLabel) RETURN COUNT { MATCH (n)-[r:E]->() } AS d";
    let null_res = run_cypher_on(&view, cypher).expect(cypher);
    assert_eq!(null_res, vec![vec![Value::Int(0)]]);
    assert_eq!(
        view.nested_evals().count(),
        0,
        "null anchor should short-circuit without nested clause passes"
    );
}

#[test]
fn one_hop_count_subquery_declines_same_variable_self_loop() {
    let g = degree_fixture_with_self_loop();
    let view = ExecGraph::read(&g);
    let cypher = "MATCH (n:N {id: 'n1'}) RETURN COUNT { MATCH (n)-[r:E]->(n) } AS d";
    let self_pat = run_cypher_on(&view, cypher).expect(cypher);
    assert_eq!(self_pat, vec![vec![Value::Int(1)]]);
    assert!(
        view.nested_evals().count() > 0,
        "same-variable self-loop must decline to general walk"
    );
}

#[test]
fn one_hop_count_subquery_preserves_fallible_return_error() {
    let g = degree_fixture_base();
    let view = ExecGraph::read(&g);
    let cypher =
        "MATCH (n:N {id: 'n0'}) RETURN COUNT { MATCH (n)-[r:E]->() RETURN 1 / 0 AS x } AS d";
    let div_err = run_cypher_on(&view, cypher);
    assert!(
        div_err.is_err(),
        "fallible RETURN must still raise division-by-zero"
    );
}

#[test]
fn indexed_target_uses_the_smaller_frontier_for_correlated_count() {
    let g = Graph::default();
    exec_autocommit(
        &g,
        "CREATE (a:A {x:0}) WITH a UNWIND range(1,2048) AS i CREATE (a)-[:R {ts:i}]->(:B {x:i})",
    )
    .unwrap();
    exec_autocommit(&g, "CREATE RANGE INDEX ib FOR (b:B) ON (b.x)").unwrap();

    for body in [
        "(a)-[:R]->(b:B) WHERE b.x=1",
        "(a)-[:R]->(b:B {x:1})",
        "(a)-[:R]->(b:B) WHERE 1=b.x",
    ] {
        let query = format!("MATCH (a:A) RETURN COUNT {{ {body} }} AS c");
        let (rows, records, _) = profiled_memos(&g, &query);
        assert_eq!(rows, vec![vec![Value::Int(1)]], "{query}");
        let walks: u64 = records.iter().map(|r| r.reads.neighbor_walks).sum();
        assert_eq!(walks, 1, "{query}");
        assert!(
            records.iter().any(|r| r.expand_into.reversed == 1),
            "{query}"
        );
    }
    let (rows, records, _) = profiled_memos(
        &g,
        "MATCH (a:A) RETURN COUNT { (a)-[:R]->(b:B) WHERE b.x=4097 } AS c",
    );
    assert_eq!(rows, vec![vec![Value::Int(0)]]);
    assert!(records.iter().all(|r| r.reads.neighbor_walks == 0));
}

#[test]
fn indexed_count_keeps_parallel_edges_duplicate_keys_and_outer_rows() {
    let g = Graph::default();
    exec_autocommit(
        &g,
        "CREATE (a:A {id:1}), (z:A {id:2}), (b:B {x:1}), (c:B {x:2}), (d:B {x:2}), \
         (a)-[:R]->(b), (a)-[:R]->(b), (a)-[:R]->(c), (a)-[:R]->(d), \
         (z)-[:R]->(c), (z)-[:S]->(b)",
    )
    .unwrap();
    exec_autocommit(&g, "CREATE RANGE INDEX ib FOR (b:B) ON (b.x)").unwrap();
    let read = ExecGraph::read(&g);
    let query = "MATCH (a:A) RETURN a.id AS id, COUNT { (a)-[:R]->(b:B) WHERE b.x=1 } AS single, \
                 COUNT { (a)-[:R]->(b:B {x:2}) } AS duplicates, \
                 COUNT { (a)-[:R]->(b:B) WHERE b.x=null } AS absent ORDER BY id";
    let expected = vec![
        vec![Value::Int(1), Value::Int(2), Value::Int(2), Value::Int(0)],
        vec![Value::Int(2), Value::Int(0), Value::Int(1), Value::Int(0)],
    ];
    assert_eq!(run_cypher_on(&read, query).unwrap(), expected);
    let null_anchor = "OPTIONAL MATCH (a:Missing) RETURN COUNT { (a)-[:R]->(b:B {x:1}) } AS c";
    assert_eq!(
        run_cypher_on(&read, null_anchor).unwrap(),
        vec![vec![Value::Int(0)]]
    );

    let scratch = write_scratch(&g);
    let tx = ExecGraph::write(&g, &scratch);
    run_cypher_on(&tx, "MATCH (a:A {id:2}) CREATE (a)-[:R]->(:B {x:1})").unwrap();
    let mut changed = expected.clone();
    changed[1][1] = Value::Int(1);
    assert_eq!(run_cypher_on(&tx, query).unwrap(), changed);
    assert_eq!(run_cypher_on(&read, query).unwrap(), expected);
}

#[test]
fn indexed_count_checks_loops_residuals_and_fallible_expressions() {
    let g = Graph::default();
    exec_autocommit(
        &g,
        "CREATE (a:A:B {x:1}), (a)-[:R]->(a), (a)-[:R]->(:B {x:2})",
    )
    .unwrap();
    exec_autocommit(&g, "CREATE RANGE INDEX ib FOR (b:B) ON (b.x)").unwrap();
    let read = ExecGraph::read(&g);
    let query = "MATCH (a:A) RETURN COUNT { (a)-[:R]-(b:B {x:1}) } AS loops, \
                 COUNT { (a)-[:R]->(b:B {x:1}) WHERE b.x=2 } AS rejected";
    assert_eq!(
        run_cypher_on(&read, query).unwrap(),
        vec![vec![Value::Int(1), Value::Int(0)]]
    );
    let error = run_cypher_on(
        &read,
        "MATCH (a:A) RETURN COUNT { MATCH (a)-[:R]->(b:B {x:2}) RETURN 1/0 AS v } AS c",
    );
    assert!(matches!(
        error,
        Err(relate_core::Error::Arithmetic(
            relate_core::ArithmeticFailure::DivisionByZero
        ))
    ));
}
