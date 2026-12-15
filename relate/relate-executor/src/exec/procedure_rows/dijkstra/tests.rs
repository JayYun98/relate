use relate_core::Value;

use crate::exec::test_support::{exec_autocommit, exec_cypher, Builder};

#[test]
fn k_shortest_paths_rank_by_weight_not_hops() {
    let g = Builder::new().done();
    exec_autocommit(
        &g,
        "CREATE (a:A)-[:ROAD {w:12}]->(t:T),
       (a)-[:ROAD {w:1}]->(:X)-[:ROAD {w:1}]->(t),
       (a)-[:ROAD {w:1}]->(:X)-[:ROAD {w:1}]->(:X)-[:ROAD {w:1}]->(t)",
    )
    .unwrap();
    let query = "MATCH (a:A),(t:T)
       CALL apoc.algo.kShortestPaths(a,t,'ROAD>','w',2)
       YIELD path,weight RETURN length(path) AS hops,weight";
    let result = exec_cypher(&g, query);
    assert_eq!(
        result.rows,
        vec![
            vec![Value::Int(2), Value::Float(2.0)],
            vec![Value::Int(3), Value::Float(3.0)],
        ]
    );
    use crate::exec::test_support::{profiled_params, record_for};
    let params = std::collections::BTreeMap::from([("k".into(), Value::Int(2))]);
    for q in [
        query,
        "MATCH (a:A),(t:T)
        CALL apoc.algo.kShortestPaths(t,a,'<ROAD','w',$k)
        YIELD path,weight RETURN length(path) AS hops,weight",
    ] {
        let records = profiled_params(&g, q, &params);
        let call = record_for(&records, 1);
        assert_eq!(call.rows, Some(2));
        assert!(call.kernel.is_none());
    }
}

#[test]
fn k_shortest_matches_exhaustive_simple_routes_in_a_cyclic_multigraph() {
    let g = Builder::new().done();
    exec_autocommit(
        &g,
        "CREATE (a:A)-[:R {w:0}]->(b:B)-[:R {w:1}]->(t:T),
        (a)-[:R {w:0}]->(b), (a)-[:R {w:2}]->(c:C), (b)-[:R {w:0}]->(c),
        (c)-[:R {w:0}]->(b), (c)-[:R {w:0}]->(a), (c)-[:R {w:1}]->(t),
        (b)-[:R {w:0}]->(b), (a)-[:R {w:9}]->(t)",
    )
    .unwrap();
    for (pattern, filter) in [
        ("-[:R*1..3]->", "R>|R>"),
        ("-[:R*1..3]-", "R"),
        ("<-[:R*1..3]-", "<R"),
    ] {
        let exhaustive = exec_cypher(
            &g,
            &format!(
                "MATCH p=(a:A){pattern}(t:T)
            WHERE all(n IN nodes(p) WHERE single(m IN nodes(p) WHERE m = n))
            RETURN reduce(cost=0.0,r IN relationships(p)|cost+r.w) AS cost,
            [r IN relationships(p) | id(r)] AS ids ORDER BY cost, ids"
            ),
        );
        let query = |k| {
            format!(
                "MATCH (a:A),(t:T)
            CALL apoc.algo.kShortestPaths(a,t,'{filter}','w',{k})
            YIELD path,weight RETURN weight, [r IN relationships(path) | id(r)] AS ids"
            )
        };
        let all = exec_cypher(&g, &query(64)).rows;
        assert_eq!(
            all.iter().map(|r| &r[0]).collect::<Vec<_>>(),
            exhaustive.rows.iter().map(|r| &r[0]).collect::<Vec<_>>(),
            "{filter}"
        );
        for k in [1, 2, 4, 8] {
            assert_eq!(exec_cypher(&g, &query(k)).rows, all[..k.min(all.len())]);
        }
        let mut expected = exhaustive.rows;
        for row in all {
            let idx = expected
                .iter()
                .position(|r| *r == row)
                .expect("unique simple route with its exact weight");
            expected.swap_remove(idx);
        }
        assert!(expected.is_empty());
    }
}

#[test]
fn k_shortest_validates_reachable_weights_and_arguments() {
    use crate::exec::test_support::expect_write_error;
    use relate_core::Error;

    let b = Builder::new();
    let a = b.node("a", &["A"]);
    let x = b.node("x", &["X"]);
    let t = b.node("t", &["T"]);
    b.rel(a, t, "R", &[("w", Value::Int(2))]);
    b.rel(a, x, "R", &[("w", Value::Int(8))]);
    for (ty, weight) in [
        ("NEG", Value::Int(-7)),
        ("BAD", Value::String("1".into())),
        ("INF", Value::Float(f64::INFINITY)),
        ("NAN", Value::Float(f64::NAN)),
    ] {
        b.rel(x, t, ty, &[("w", weight)]);
    }
    let g = b.done();
    let query = |filter: &str, tail: &str| {
        format!(
            "MATCH (a:A),(t:T)
        CALL apoc.algo.kShortestPaths(a,t,'{filter}','w',{tail}) YIELD weight RETURN weight"
        )
    };
    for ty in ["NEG", "BAD", "INF", "NAN"] {
        let err = expect_write_error(&g, &query(&format!("R>|{ty}>"), "1,1.0"));
        assert!(matches!(err, Error::ArgumentError(_)), "{err:?}");
    }
    for tail in ["0", "-1", "65", "null", "1,-1"] {
        let err = expect_write_error(&g, &query("R>", tail));
        assert!(matches!(err, Error::ArgumentError(_)), "{err:?}");
    }
    assert!(matches!(
        expect_write_error(&g, &query("R>", "1.5")),
        Error::InvalidArgumentType(_)
    ));
    assert_eq!(
        exec_cypher(&g, &query("R>", "1")).rows,
        vec![vec![Value::Float(2.0)]]
    );
}

#[test]
fn k_shortest_handles_missing_weights_endpoints_and_write_overlay() {
    use crate::exec::test_support::{exec_write, write_scratch};
    let g = Builder::new().done();
    let scratch = write_scratch(&g);
    exec_write(
        &g,
        &scratch,
        "CREATE (a:A)-[:R]->(t:T), (a)-[:R {w:4}]->(t)",
    )
    .unwrap();
    let run = |args: &str| {
        exec_write(
            &g,
            &scratch,
            &format!(
                "MATCH (a:A),(t:T)
        CALL apoc.algo.kShortestPaths({args}) YIELD path,weight RETURN length(path),weight"
            ),
        )
        .unwrap()
        .rows
    };
    let four = vec![Value::Int(1), Value::Float(4.0)];
    assert_eq!(run("a,t,'R>','w',3"), vec![four.clone()]);
    assert_eq!(
        run("t,a,'<R','w',3,1.5"),
        vec![vec![Value::Int(1), Value::Float(1.5)], four]
    );
    assert_eq!(
        run("a,a,'','w',3"),
        vec![vec![Value::Int(0), Value::Float(0.0)]]
    );
    assert!(run("t,a,'R>','w',3").is_empty());
    assert!(run("null,t,'','w',3").is_empty());
    assert!(exec_cypher(&g, "MATCH (a:A) RETURN a").rows.is_empty());
}

#[test]
fn k_shortest_observes_cancellation_and_workspace_limits() {
    use crate::overlay::ExecGraph;
    use crate::procedure_registry::builtin_procedure_signature;
    use crate::test_support::{assert_pool_refusal, capped_ledger};
    use relate_core::tokens::{workspace_meter, LedgerGuard};
    use relate_core::{CancelToken, Error};
    use std::collections::BTreeMap;

    let b = Builder::new();
    let start = b.anon(&[]);
    let mut end = start;
    for _ in 0..32 {
        let next = b.anon(&[]);
        b.edge(end, next);
        b.edge(end, next);
        end = next;
    }
    let g = b.done();
    let graph = ExecGraph::read(&g);
    let sig = builtin_procedure_signature("apoc.algo.kShortestPaths").unwrap();
    let mut args = BTreeMap::from([
        (
            "startNode".into(),
            Value::from_node(graph.node(start).unwrap()),
        ),
        ("endNode".into(), Value::from_node(graph.node(end).unwrap())),
        ("relTypesAndDirections".into(), Value::String("E>".into())),
        ("weightPropertyName".into(), Value::String("w".into())),
        ("defaultWeight".into(), Value::Int(1)),
        ("k".into(), Value::Int(64)),
    ]);
    let token = CancelToken::new();
    token.cancel();
    let cancelled = ExecGraph::read(&g).with_cancel(Some(&token));
    let run = |view: &ExecGraph<'_>, args: &BTreeMap<String, Value>| {
        super::super::builtin_procedure_rows(view, sig, None, args)
    };
    assert!(matches!(run(&cancelled, &args), Err(Error::Cancelled)));
    {
        let mut ledger = capped_ledger(16 * 1024);
        let _guard = LedgerGuard::install(&mut ledger);
        assert_pool_refusal(run(&graph, &args).unwrap_err());
        assert_eq!(workspace_meter().unwrap().0, 0);
    }
    args.insert("k".into(), Value::Int(2));
    let mut ledger = capped_ledger(16 * 1024);
    let _guard = LedgerGuard::install(&mut ledger);
    let rows = run(&graph, &args).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["weight"], Value::Float(32.0));
    assert_eq!(rows[1]["weight"], Value::Float(32.0));
}
