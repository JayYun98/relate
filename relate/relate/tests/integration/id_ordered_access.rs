//! End-to-end correctness and `PROFILE` db-hit tests for ID-ordered access
//! paths (REL8-3014):
//! 1. Node id-range seek (`WHERE id(n) > / >= / < / <= $a`, mirrored, inline)
//! 2. Reverse node id-order scan (`ORDER BY id(n) DESC LIMIT k`)
//! 3. Relationship id-order scan & id-range seek (`ORDER BY id(r) [ASC|DESC]`,
//!    `WHERE id(r) > $a`, typed/untyped/incoming/undirected)
//! 4. Exactness-window O(1) `SKIP` jump into dense `IdVec` + decline parity
//!    under holes, uncommitted transaction writes, and `DISTINCT`.

use std::collections::BTreeMap;

use crate::common;

use common::plan::{plan, rung, served, tree_metric};
use common::rows::{run, run_with_params};
use relate::{Connection, Database, QueryResult, Value};

fn build_chain_db(n: i64) -> (Database, Connection) {
    let db = Database::open(":memory:").unwrap();
    let mut c = db.connect().unwrap();
    run_with_params(
        &mut c,
        "UNWIND range(0, $last) AS i CREATE (:Item {v: i})",
        BTreeMap::from([("last".to_string(), Value::Int(n - 1))]),
    );
    run_with_params(
        &mut c,
        "UNWIND range(0, $last) AS i
         MATCH (a:Item {v: i}), (b:Item {v: i + 1})
         CREATE (a)-[:KNOWS {w: i}]->(b)",
        BTreeMap::from([("last".to_string(), Value::Int(n - 2))]),
    );
    (db, c)
}

fn col_ints(res: &QueryResult, col: usize) -> Vec<i64> {
    res.rows
        .iter()
        .map(|row| match row.get(col) {
            Some(Value::Int(v)) => *v,
            other => panic!("expected Int at col {col}, got {other:?}"),
        })
        .collect()
}

fn profile_db_hits(res: &QueryResult) -> u64 {
    tree_metric(plan(res), |m| m.db_hits)
}

#[test]
fn node_id_range_seek_is_exact_and_size_independent() {
    let (_db_s, mut small) = build_chain_db(500);
    let (_db_l, mut large) = build_chain_db(5_000);

    for (c, n) in [(&mut small, 500i64), (&mut large, 5_000i64)] {
        let cutoff = n - 10;
        let expected: Vec<i64> = (cutoff..n).collect();
        let params = BTreeMap::from([("a".to_string(), Value::Int(cutoff))]);

        // Perturbations: >=, >, mirrored <=, inline WHERE, literal, compound.
        let r_gte = run_with_params(
            c,
            "PROFILE MATCH (n) WHERE id(n) >= $a RETURN id(n)",
            params.clone(),
        );
        assert_eq!(col_ints(&r_gte, 0), expected);

        let r_gt = run_with_params(
            c,
            "PROFILE MATCH (n) WHERE id(n) > $a RETURN id(n)",
            BTreeMap::from([("a".to_string(), Value::Int(cutoff - 1))]),
        );
        assert_eq!(col_ints(&r_gt, 0), expected);

        let r_mirrored = run_with_params(
            c,
            "PROFILE MATCH (n) WHERE $a <= id(n) RETURN id(n)",
            params.clone(),
        );
        assert_eq!(col_ints(&r_mirrored, 0), expected);

        let r_inline = run_with_params(
            c,
            "PROFILE MATCH (n WHERE id(n) >= $a) RETURN id(n)",
            params.clone(),
        );
        assert_eq!(col_ints(&r_inline, 0), expected);

        let r_literal = run(
            c,
            &format!("PROFILE MATCH (n) WHERE id(n) >= {cutoff} RETURN id(n)"),
        );
        assert_eq!(col_ints(&r_literal, 0), expected);

        let r_band = run_with_params(
            c,
            "PROFILE MATCH (n) WHERE id(n) >= $a AND id(n) < $b RETURN id(n)",
            BTreeMap::from([
                ("a".to_string(), Value::Int(cutoff)),
                ("b".to_string(), Value::Int(n - 5)),
            ]),
        );
        assert_eq!(col_ints(&r_band, 0), (cutoff..n - 5).collect::<Vec<_>>());

        // Empty and null bounds return 0 rows.
        let r_empty = run_with_params(
            c,
            "PROFILE MATCH (n) WHERE id(n) > $a AND id(n) < $a RETURN id(n)",
            params.clone(),
        );
        assert!(r_empty.rows.is_empty());

        let r_null = run_with_params(
            c,
            "PROFILE MATCH (n) WHERE id(n) > $a RETURN id(n)",
            BTreeMap::from([("a".to_string(), Value::Null)]),
        );
        assert!(r_null.rows.is_empty());

        // Db hits must be O(10), never O(n).
        for (name, r) in [
            ("gte", &r_gte),
            ("gt", &r_gt),
            ("mirrored", &r_mirrored),
            ("inline", &r_inline),
            ("literal", &r_literal),
        ] {
            let hits = profile_db_hits(r);
            assert!(
                hits <= 80,
                "{name} at n={n} scanned too many db_hits: {hits}, plan: {:#?}",
                plan(r)
            );
        }
    }

    // Graph-size independence: db_hits at n=5000 matches n=500.
    let small_hits = profile_db_hits(&run_with_params(
        &mut small,
        "PROFILE MATCH (n) WHERE id(n) >= $a RETURN id(n)",
        BTreeMap::from([("a".to_string(), Value::Int(490))]),
    ));
    let large_hits = profile_db_hits(&run_with_params(
        &mut large,
        "PROFILE MATCH (n) WHERE id(n) >= $a RETURN id(n)",
        BTreeMap::from([("a".to_string(), Value::Int(4_990))]),
    ));
    assert_eq!(small_hits, large_hits);
}

#[test]
fn reverse_node_id_order_scan_is_exact_and_size_independent() {
    let (_db_s, mut small) = build_chain_db(500);
    let (_db_l, mut large) = build_chain_db(5_000);

    let r_small = run(
        &mut small,
        "PROFILE MATCH (n) RETURN id(n), n.v ORDER BY id(n) DESC LIMIT 10",
    );
    let r_large = run(
        &mut large,
        "PROFILE MATCH (n) RETURN id(n), n.v ORDER BY id(n) DESC LIMIT 10",
    );

    assert_eq!(col_ints(&r_small, 0), (490..500).rev().collect::<Vec<_>>());
    assert_eq!(col_ints(&r_small, 1), (490..500).rev().collect::<Vec<_>>());
    assert_eq!(
        col_ints(&r_large, 0),
        (4_990..5_000).rev().collect::<Vec<_>>()
    );
    assert_eq!(
        col_ints(&r_large, 1),
        (4_990..5_000).rev().collect::<Vec<_>>()
    );

    let h_small = profile_db_hits(&r_small);
    let h_large = profile_db_hits(&r_large);
    assert_eq!(h_small, h_large);
    assert!(h_large <= 128, "reverse scan db_hits too high: {h_large}");

    // Combined range bound + DESC + LIMIT (clause and inline WHERE).
    let params = BTreeMap::from([("a".to_string(), Value::Int(4_500))]);
    let r_clause = run_with_params(
        &mut large,
        "PROFILE MATCH (n) WHERE id(n) < $a RETURN id(n) ORDER BY id(n) DESC LIMIT 10",
        params.clone(),
    );
    let r_inline = run_with_params(
        &mut large,
        "PROFILE MATCH (n WHERE id(n) < $a) RETURN id(n) ORDER BY id(n) DESC LIMIT 10",
        params,
    );
    let expected: Vec<i64> = (4_490..4_500).rev().collect();
    assert_eq!(col_ints(&r_clause, 0), expected);
    assert_eq!(col_ints(&r_inline, 0), expected);
    assert!(profile_db_hits(&r_clause) <= 128);
    assert!(
        profile_db_hits(&r_inline) <= 128,
        "inline DESC db_hits: {}, plan: {:#?}",
        profile_db_hits(&r_inline),
        plan(&r_inline)
    );
}

#[test]
fn relationship_id_order_and_range_scan_are_exact_and_size_independent() {
    let (_db_s, mut small) = build_chain_db(500);
    let (_db_l, mut large) = build_chain_db(5_000);

    // ASC and DESC relationship id scans with endpoint projections.
    for (dir, small_exp, large_exp) in [
        (
            "ASC",
            (0..10).collect::<Vec<i64>>(),
            (0..10).collect::<Vec<i64>>(),
        ),
        (
            "DESC",
            (489..499).rev().collect::<Vec<i64>>(),
            (4_989..4_999).rev().collect::<Vec<i64>>(),
        ),
    ] {
        let q = format!(
            "PROFILE MATCH (a)-[r]->(b) RETURN id(r), id(a), id(b) ORDER BY id(r) {dir} LIMIT 10"
        );
        let rs = run(&mut small, &q);
        let rl = run(&mut large, &q);
        assert_eq!(col_ints(&rs, 0), small_exp);
        assert_eq!(col_ints(&rl, 0), large_exp);
        assert_eq!(col_ints(&rl, 1), large_exp);
        assert_eq!(
            col_ints(&rl, 2),
            large_exp.iter().map(|&x| x + 1).collect::<Vec<_>>()
        );
        let hs = profile_db_hits(&rs);
        let hl = profile_db_hits(&rl);
        assert_eq!(hs, hl, "rel {dir} db_hits should be size-independent");
        assert!(hl <= 128, "rel {dir} db_hits too high: {hl}");

        // Typed :KNOWS scan.
        let qt =
            format!("PROFILE MATCH (a)-[r:KNOWS]->(b) RETURN id(r) ORDER BY id(r) {dir} LIMIT 10");
        let rlt = run(&mut large, &qt);
        assert_eq!(col_ints(&rlt, 0), large_exp);
        assert!(profile_db_hits(&rlt) <= 128);
    }

    // Incoming direction reverses (a, b).
    let r_in = run(
        &mut large,
        "PROFILE MATCH (a)<-[r]-(b) RETURN id(r), id(a), id(b) ORDER BY id(r) ASC LIMIT 5",
    );
    assert_eq!(col_ints(&r_in, 0), vec![0, 1, 2, 3, 4]);
    assert_eq!(col_ints(&r_in, 1), vec![1, 2, 3, 4, 5]);
    assert_eq!(col_ints(&r_in, 2), vec![0, 1, 2, 3, 4]);

    // Undirected emits 2 rows per non-self-loop rel in id(r) order.
    let r_both = run(
        &mut large,
        "PROFILE MATCH (a)-[r]-(b) RETURN id(r) ORDER BY id(r) ASC LIMIT 6",
    );
    assert_eq!(col_ints(&r_both, 0), vec![0, 0, 1, 1, 2, 2]);
    assert!(profile_db_hits(&r_both) <= 128);

    // Relationship id-range seek without ORDER BY.
    let r_seek = run_with_params(
        &mut large,
        "PROFILE MATCH (a)-[r]->(b) WHERE id(r) >= $a RETURN id(r)",
        BTreeMap::from([("a".to_string(), Value::Int(4_989))]),
    );
    assert_eq!(col_ints(&r_seek, 0), (4_989..4_999).collect::<Vec<_>>());
    assert!(profile_db_hits(&r_seek) <= 128);
    // Inline element WHERE predicates on a single-hop relationship must not be
    // dropped when an id(r) range predicate is also present.
    let r_inline_rel = run(
        &mut large,
        "MATCH (a WHERE a.v >= 4995)-[r]->(b) WHERE id(r) >= 4989 RETURN id(r) ORDER BY id(r)",
    );
    assert_eq!(col_ints(&r_inline_rel, 0), vec![4_995, 4_996, 4_997, 4_998]);

    // Multi-pattern MATCH with id(r) range + predicate over a later pattern
    // variable must not raise UndefinedVariable on the partial row.
    let r_multi = run(
        &mut large,
        "MATCH (a)-[r]->(b), (c) WHERE id(r) >= 4996 AND c.v = 0 RETURN id(r), id(c) ORDER BY id(r)",
    );
    assert_eq!(col_ints(&r_multi, 0), vec![4_996, 4_997, 4_998]);
    // Multi-pattern MATCH with ORDER BY id(r) SKIP / LIMIT must not claim an
    // O(1) dense SKIP jump or stop early across pattern 1's rows.
    let r_multi_order = run(
        &mut large,
        "MATCH (c), (a)-[r]->(b) WHERE c.v < 2 RETURN id(r), c.v ORDER BY id(r) ASC SKIP 2 LIMIT 3",
    );
    assert_eq!(col_ints(&r_multi_order, 0), vec![1, 1, 2]);
}

#[test]
fn relationship_id_extrema_stop_at_the_first_visible_match() {
    let (_db, mut c) = build_chain_db(258);
    run(
        &mut c,
        "CREATE ()-[:RARE]->(), ()-[:OTHER]->(), ()-[:RARE]->(), ()-[:OTHER]->()",
    );
    run(
        &mut c,
        "MATCH ()-[r]->() WHERE id(r) IN [0, 256, 260] DELETE r",
    );

    for (pattern, min, max) in [
        ("()-[r]->()", 1, 259),
        ("()-[r:KNOWS]->()", 1, 255),
        ("(a)<-[r:RARE]-(b)", 257, 259),
    ] {
        for (agg, expected) in [("min", min), ("max", max)] {
            let query = format!("PROFILE MATCH {pattern} RETURN {agg}(id(r)) AS x");
            let result = run(&mut c, &query);
            assert_eq!(result.rows, vec![vec![Value::Int(expected)]], "{query}");
            assert_eq!(
                served(plan(&result)).and_then(rung),
                Some(relate::KernelRung::Walker),
                "{query}"
            );
            assert_eq!(profile_db_hits(&result), 1, "{query}: {:#?}", plan(&result));
            let full = run(
                &mut c,
                &format!("MATCH {pattern} RETURN {agg}(id(r) + 0) AS x"),
            );
            assert_eq!(result.rows, full.rows, "{query}");
        }
    }
}

#[test]
fn relationship_id_extrema_preserve_empty_and_transaction_visibility() {
    let db = Database::open(":memory:").unwrap();
    let mut c = db.connect().unwrap();
    let check = |c: &mut Connection, lo, hi| {
        for (agg, expected) in [("min", lo), ("max", hi)] {
            let q = format!("MATCH ()-[r:R]->() RETURN {agg}(id(r)) AS x");
            assert_eq!(run(c, &q).rows, vec![vec![expected]], "{q}");
        }
    };
    check(&mut c, Value::Null, Value::Null);
    assert_eq!(
        run(&mut c, "MATCH ()-[r]->() RETURN max(id(r))").rows,
        vec![vec![Value::Null]]
    );
    run(&mut c, "CREATE ()-[:OTHER]->()");
    check(&mut c, Value::Null, Value::Null);
    run(&mut c, "CREATE ()-[:R]->(), ()-[:R]->()");
    c.begin().unwrap();
    run(&mut c, "MATCH ()-[r:R]->() WHERE id(r) = 1 DELETE r");
    run(&mut c, "CREATE ()-[:R]->()");
    check(&mut c, Value::Int(2), Value::Int(3));
    c.rollback().unwrap();
    check(&mut c, Value::Int(1), Value::Int(2));
    run(&mut c, "MATCH ()-[r:R]->() DELETE r");
    check(&mut c, Value::Null, Value::Null);
}

#[test]
fn relationship_id_extrema_respect_other_match_and_aggregate_constraints() {
    let (_db, mut c) = build_chain_db(8);
    for (q, expected) in [
        (
            "MATCH ()-[r:KNOWS]->() WHERE r.w < 4 RETURN max(id(r))",
            Value::Int(3),
        ),
        ("MATCH ()-[r {w: 4}]->() RETURN min(id(r))", Value::Int(4)),
        ("MATCH ()-[r]-() RETURN max(id(r))", Value::Int(6)),
        ("MATCH (a {v: 3})-[r]-(b) RETURN min(id(r))", Value::Int(2)),
        ("MATCH (a)-[r]->(a) RETURN max(id(r))", Value::Null),
        ("MATCH (a)-[r]->(b) RETURN max(id(b))", Value::Int(7)),
    ] {
        assert_eq!(run(&mut c, q).rows, vec![vec![expected]], "{q}");
    }
    let both = run(
        &mut c,
        "MATCH ()-[r]->() RETURN min(id(r)), max(id(r)), count(*)",
    );
    assert_eq!(
        both.rows,
        vec![vec![Value::Int(0), Value::Int(6), Value::Int(7)]]
    );
}

#[test]
fn dense_skip_jump_for_nodes_is_o1_and_size_independent() {
    let (_db_s, mut small) = build_chain_db(500);
    let (_db_l, mut large) = build_chain_db(5_000);

    let r_asc_small = run(
        &mut small,
        "PROFILE MATCH (n) RETURN id(n) ORDER BY id(n) ASC SKIP 250 LIMIT 10",
    );
    let r_asc_large = run(
        &mut large,
        "PROFILE MATCH (n) RETURN id(n) ORDER BY id(n) ASC SKIP 4000 LIMIT 10",
    );
    assert_eq!(col_ints(&r_asc_small, 0), (250..260).collect::<Vec<_>>());
    assert_eq!(
        col_ints(&r_asc_large, 0),
        (4_000..4_010).collect::<Vec<_>>()
    );
    assert_eq!(profile_db_hits(&r_asc_small), profile_db_hits(&r_asc_large));
    assert!(profile_db_hits(&r_asc_large) <= 128);

    let r_desc_small = run(
        &mut small,
        "PROFILE MATCH (n) RETURN id(n) ORDER BY id(n) DESC SKIP 250 LIMIT 10",
    );
    let r_desc_large = run(
        &mut large,
        "PROFILE MATCH (n) RETURN id(n) ORDER BY id(n) DESC SKIP 4000 LIMIT 10",
    );
    assert_eq!(
        col_ints(&r_desc_small, 0),
        (240..250).rev().collect::<Vec<_>>()
    );
    assert_eq!(
        col_ints(&r_desc_large, 0),
        (990..1_000).rev().collect::<Vec<_>>()
    );
    assert_eq!(
        profile_db_hits(&r_desc_small),
        profile_db_hits(&r_desc_large)
    );
    assert!(profile_db_hits(&r_desc_large) <= 128);

    // SKIP >= N returns 0 rows with 0 db hits.
    let r_past = run(
        &mut large,
        "PROFILE MATCH (n) RETURN id(n) ORDER BY id(n) ASC SKIP 10000 LIMIT 10",
    );
    assert!(r_past.rows.is_empty());
    assert_eq!(profile_db_hits(&r_past), 0);
}

#[test]
fn dense_skip_jump_for_relationships_is_o1_and_size_independent() {
    let (_db_s, mut small) = build_chain_db(500);
    let (_db_l, mut large) = build_chain_db(5_000);

    let rr_asc_small = run(
        &mut small,
        "PROFILE MATCH (a)-[r]->(b) RETURN id(r) ORDER BY id(r) ASC SKIP 250 LIMIT 10",
    );
    let rr_asc_large = run(
        &mut large,
        "PROFILE MATCH (a)-[r]->(b) RETURN id(r) ORDER BY id(r) ASC SKIP 4000 LIMIT 10",
    );
    assert_eq!(col_ints(&rr_asc_small, 0), (250..260).collect::<Vec<_>>());
    assert_eq!(
        col_ints(&rr_asc_large, 0),
        (4_000..4_010).collect::<Vec<_>>()
    );
    assert_eq!(
        profile_db_hits(&rr_asc_small),
        profile_db_hits(&rr_asc_large)
    );
    assert!(profile_db_hits(&rr_asc_large) <= 128);

    let rr_desc_large = run(
        &mut large,
        "PROFILE MATCH (a)-[r]->(b) RETURN id(r) ORDER BY id(r) DESC SKIP 4000 LIMIT 10",
    );
    assert_eq!(
        col_ints(&rr_desc_large, 0),
        (989..999).rev().collect::<Vec<_>>()
    );
    assert!(profile_db_hits(&rr_desc_large) <= 128);
}

#[test]
fn dense_skip_declines_cleanly_when_store_has_holes() {
    let (_db, mut small) = build_chain_db(500);
    run(&mut small, "MATCH (n) WHERE id(n) = 5 DETACH DELETE n");

    let r_hole_asc = run(
        &mut small,
        "MATCH (n) RETURN id(n) ORDER BY id(n) ASC SKIP 10 LIMIT 5",
    );
    assert_eq!(col_ints(&r_hole_asc, 0), vec![11, 12, 13, 14, 15]);

    let r_hole_desc = run(
        &mut small,
        "MATCH (n) RETURN id(n) ORDER BY id(n) DESC SKIP 10 LIMIT 5",
    );
    assert_eq!(col_ints(&r_hole_desc, 0), vec![489, 488, 487, 486, 485]);

    let rr_hole_asc = run(
        &mut small,
        "MATCH (a)-[r]->(b) RETURN id(r) ORDER BY id(r) ASC SKIP 10 LIMIT 5",
    );
    assert_eq!(col_ints(&rr_hole_asc, 0), vec![12, 13, 14, 15, 16]);
}

#[test]
fn dense_skip_declines_cleanly_under_uncommitted_tx_writes() {
    let (_db, mut c) = build_chain_db(500);
    c.begin().unwrap();
    run(&mut c, "MATCH (n) WHERE id(n) = 2 DETACH DELETE n");
    run(&mut c, "CREATE (:Item {v: 99999})");
    let r_tx_asc = run(
        &mut c,
        "MATCH (n) RETURN id(n) ORDER BY id(n) ASC SKIP 5 LIMIT 3",
    );
    assert_eq!(col_ints(&r_tx_asc, 0), vec![6, 7, 8]);
    let r_tx_desc = run(
        &mut c,
        "MATCH (n) RETURN id(n) ORDER BY id(n) DESC SKIP 0 LIMIT 3",
    );
    assert_eq!(col_ints(&r_tx_desc, 0), vec![500, 499, 498]);

    // Bounded id-range scans inside an explicit tx must keep entities updated
    // in the current write batch even when `max < span` (`include_overflow = false`).
    run(&mut c, "MATCH (n) WHERE id(n) = 15 SET n.v = 9999");
    let r_tx_node_range = run(
        &mut c,
        "MATCH (n) WHERE id(n) >= 14 AND id(n) <= 16 RETURN id(n), n.v ORDER BY id(n)",
    );
    assert_eq!(col_ints(&r_tx_node_range, 0), vec![14, 15, 16]);
    assert_eq!(col_ints(&r_tx_node_range, 1), vec![14, 9999, 16]);

    run(&mut c, "MATCH ()-[r]->() WHERE id(r) = 15 SET r.w = 8888");
    let r_tx_rel_range = run(
        &mut c,
        "MATCH (a)-[r]->(b) WHERE id(r) >= 14 AND id(r) <= 16 RETURN id(r), r.w ORDER BY id(r)",
    );
    assert_eq!(col_ints(&r_tx_rel_range, 0), vec![14, 15, 16]);
    assert_eq!(col_ints(&r_tx_rel_range, 1), vec![14, 8888, 16]);
    c.rollback().unwrap();
}

#[test]
fn dense_skip_declines_for_distinct_non_id_order_and_varlen_rel() {
    let (_db, mut c) = build_chain_db(500);

    let r_distinct = run(
        &mut c,
        "MATCH (n) RETURN DISTINCT id(n) ORDER BY id(n) ASC SKIP 100 LIMIT 5",
    );
    assert_eq!(col_ints(&r_distinct, 0), vec![100, 101, 102, 103, 104]);

    let r_expr_order = run(&mut c, "MATCH (n) RETURN n.v ORDER BY -n.v SKIP 10 LIMIT 5");
    assert_eq!(col_ints(&r_expr_order, 0), vec![489, 488, 487, 486, 485]);

    let r_varlen = run(&mut c, "MATCH (a)-[r*1]->(b) RETURN size(r) LIMIT 3");
    assert_eq!(col_ints(&r_varlen, 0), vec![1, 1, 1]);
}
