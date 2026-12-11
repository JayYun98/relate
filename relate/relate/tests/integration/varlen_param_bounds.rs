//! A parameter as a variable-length hop bound (ADR-0869, preview
//! `varlen-param-bounds`): the plan is the literal spelling's plan, the bound
//! is validated like a `LIMIT` operand, and reuse requires every bound to match.

use std::collections::BTreeMap;

use crate::common;
use common::fixtures::gated_connection;
use common::plan::{operators, plan};
use common::rows::{err_text, run_with_params, scalar_one};
use common::values::params;
use relate::{PlanCacheOutcome, PreviewFeature, Value};
use relate_core::ErrorKind;

/// A chain of five relationships starting at `(:A)`.
fn chain() -> relate::Connection {
    let mut conn = gated_connection(&[PreviewFeature::VarlenParamBounds]);
    common::rows::run(
        &mut conn,
        "CREATE (:A)-[:R]->()-[:R]->()-[:R]->()-[:R]->()-[:R]->()",
    );
    conn
}

fn reach(conn: &mut relate::Connection, bound: &str, n: Value) -> Value {
    let query = format!("MATCH (:A)-[:R*{bound}]->(b) RETURN count(b) AS c");
    common::rows::row_with_params(conn, &query, params(&[("n", n)])).remove(0)
}

#[test]
fn a_parameter_bound_walks_as_far_as_the_value_says() {
    let mut conn = chain();
    for (n, expected) in [(0, 0), (1, 1), (2, 2), (3, 3), (10, 5)] {
        assert_eq!(
            reach(&mut conn, "1..$n", Value::Int(n)),
            Value::Int(expected),
            "*1..$n with n = {n}"
        );
    }
    // `*$n` is exactly n hops; `*$n..` and `*..$n` fill the open end.
    assert_eq!(reach(&mut conn, "$n", Value::Int(2)), Value::Int(1));
    assert_eq!(reach(&mut conn, "$n..", Value::Int(2)), Value::Int(4));
    assert_eq!(reach(&mut conn, "..$n", Value::Int(2)), Value::Int(2));
}

#[test]
fn the_lower_and_upper_bounds_each_separate_cache_entries() {
    use PlanCacheOutcome::{HitRawFastPath, Miss};
    let mut conn = chain();
    let query = "MATCH (:A)-[:R*$lo..$hi]->(b) RETURN count(b) AS c";
    for (lo, hi, count, outcome) in [
        (1, 3, 3, Miss),
        (2, 3, 2, Miss),
        (2, 4, 3, Miss),
        (1, 3, 3, HitRawFastPath),
        (2, 3, 2, HitRawFastPath),
    ] {
        let result = run_with_params(
            &mut conn,
            query,
            params(&[("lo", Value::Int(lo)), ("hi", Value::Int(hi))]),
        );
        assert_eq!(result.rows, vec![vec![Value::Int(count)]], "{lo}..{hi}");
        assert_eq!(result.plan_cache(), outcome, "{lo}..{hi}");
    }
}

/// PROFILE plan-shape (ADR-0869): the parameter and literal spellings of one
/// bound land on the same operator tree, across the syntactic perturbations,
/// and neither declines to the per-row walker.
#[test]
fn parameter_and_literal_bounds_share_one_plan_shape() {
    let mut conn = chain();
    for (literal, parameter) in [
        (
            "MATCH (a:A)-[:R*1..3]->(b) RETURN count(b) AS c",
            "MATCH (a:A)-[:R*1..$n]->(b) RETURN count(b) AS c",
        ),
        (
            "MATCH (a:A)-[:R*3]->(b) RETURN count(b) AS c",
            "MATCH (a:A)-[:R*$n]->(b) RETURN count(b) AS c",
        ),
        // Reversed direction.
        (
            "MATCH (b)<-[:R*1..3]-(a:A) RETURN count(b) AS c",
            "MATCH (b)<-[:R*1..$n]-(a:A) RETURN count(b) AS c",
        ),
        // Clause WHERE.
        (
            "MATCH (a)-[:R*1..3]->(b) WHERE a:A RETURN count(b) AS c",
            "MATCH (a)-[:R*1..$n]->(b) WHERE a:A RETURN count(b) AS c",
        ),
    ] {
        let literal_run =
            run_with_params(&mut conn, &format!("PROFILE {literal}"), BTreeMap::new());
        let parameter_run = run_with_params(
            &mut conn,
            &format!("PROFILE {parameter}"),
            params(&[("n", Value::Int(3))]),
        );
        assert_eq!(
            operators(plan(&parameter_run)),
            operators(plan(&literal_run)),
            "{parameter}"
        );
        assert!(
            operators(plan(&parameter_run)).contains(&"Expand"),
            "{parameter}: the bound lands on the Expand operator"
        );
        assert_eq!(
            common::rows::first_column(&parameter_run),
            common::rows::first_column(&literal_run),
            "{parameter}"
        );
    }
}

#[test]
fn repeating_a_bound_reuses_its_plan_after_an_interleaved_bound() {
    use PlanCacheOutcome::{HitRawFastPath, Miss};
    let mut conn = chain();
    let query = "MATCH (:A)-[:R*1..$n]->(b) RETURN count(b) AS c";
    for (n, outcome) in [
        (2, Miss),
        (2, HitRawFastPath),
        (5, Miss),
        (2, HitRawFastPath),
    ] {
        let result = run_with_params(&mut conn, query, params(&[("n", Value::Int(n))]));
        assert_eq!(result.rows, vec![vec![Value::Int(n)]], "n = {n}");
        assert_eq!(result.plan_cache(), outcome, "n = {n}");
        if outcome == HitRawFastPath {
            assert_eq!(result.lex_parse_ms(), 0.0);
        }
    }
}

#[test]
fn template_hits_keep_caller_params_and_extracted_literals_separate_from_bounds() {
    use PlanCacheOutcome::{Bypassed, HitRawFastPath, HitTemplate, Miss};
    let mut conn = chain();
    let literal = "MATCH (:A)-[:R*1..2]->(b) RETURN count(b) AS c, $n AS n, $tag AS tag, 7 AS v";
    let first = "MATCH (:A)-[:R*1..$n]->(b) RETURN count(b) AS c, $n AS n, $tag AS tag, 7 AS v";
    let second = "MATCH (:A)-[:R*1..$n]->(b) RETURN count(b) AS c, $n AS n, $tag AS tag, 8 AS v";
    for (query, tag, literal_value, outcome) in [
        (literal, 70, 7, Miss),
        (first, 71, 7, Miss),
        (second, 72, 8, HitTemplate),
        (second, 73, 8, HitRawFastPath),
        (second, 74, 8, Bypassed),
        (literal, 75, 7, HitRawFastPath),
    ] {
        let mut args = params(&[("n", Value::Int(2)), ("tag", Value::Int(tag))]);
        if outcome == Bypassed {
            args.insert("__AUTO_INT_0__".into(), Value::Int(999));
        }
        let result = run_with_params(&mut conn, query, args);
        assert_eq!(
            result.rows,
            vec![vec![
                Value::Int(2),
                Value::Int(2),
                Value::Int(tag),
                Value::Int(literal_value)
            ]],
        );
        assert_eq!(result.plan_cache(), outcome);
    }
}

#[test]
fn a_schema_change_replans_each_bound_variant_from_its_own_query() {
    use PlanCacheOutcome::{HitRawFastPath, Miss, Replan};
    let mut conn = chain();
    let query = "MATCH (:A)-[:R*1..$n]->(b) RETURN count(b) AS c";
    let run = |conn: &mut relate::Connection, n, outcome| {
        let result = run_with_params(conn, query, params(&[("n", Value::Int(n))]));
        assert_eq!(result.plan_cache(), outcome, "n = {n}");
        assert_eq!(result.rows, vec![vec![Value::Int(n)]]);
    };
    run(&mut conn, 2, Miss);
    run(&mut conn, 5, Miss);

    common::rows::run(&mut conn, "CREATE RANGE INDEX a_id FOR (a:A) ON (a.id)");
    run(&mut conn, 2, Replan);
    run(&mut conn, 2, HitRawFastPath);
    run(&mut conn, 5, Replan);
    run(&mut conn, 5, HitRawFastPath);
}

#[test]
fn bound_variants_share_the_normal_cache_capacity() {
    let mut conn = chain();
    let query = "MATCH (:A)-[:R*1..$n]->(b) RETURN count(b) AS c";
    let mut run = |n| run_with_params(&mut conn, query, params(&[("n", Value::Int(n))]));
    for n in 1..=17 {
        let result = run(n);
        assert_eq!(result.plan_cache(), PlanCacheOutcome::Miss);
        assert_eq!(result.rows, vec![vec![Value::Int(n.min(5))]]);
    }
    assert_eq!(run(17).plan_cache(), PlanCacheOutcome::HitRawFastPath);
    assert_eq!(run(1).plan_cache(), PlanCacheOutcome::Miss);
}

fn assert_syntax_kind(error: &relate::Error, kind: ErrorKind) {
    assert!(
        matches!(error.unlocated(), relate::Error::Syntax(detail)
            if detail.split_once(": ").is_some_and(|(actual, _)| actual == kind.as_str())),
        "expected {kind:?}, got {error}"
    );
}

#[test]
fn an_unusable_bound_is_a_typed_error_before_any_traversal() {
    let mut conn = chain();
    let query = "MATCH (:A)-[:R*1..$n]->(b) RETURN count(b) AS c";
    let good = params(&[("n", Value::Int(2))]);
    run_with_params(&mut conn, query, good.clone());
    assert_eq!(
        run_with_params(&mut conn, query, good.clone()).plan_cache(),
        PlanCacheOutcome::HitRawFastPath,
    );
    for (n, kind) in [
        (Value::Null, ErrorKind::InvalidArgumentType),
        (Value::Int(-1), ErrorKind::NegativeIntegerArgument),
        (Value::Float(2.0), ErrorKind::InvalidArgumentType),
        (Value::String("2".into()), ErrorKind::InvalidArgumentType),
        (Value::Bool(true), ErrorKind::InvalidArgumentType),
        (
            Value::Int(i64::from(u32::MAX) + 1),
            ErrorKind::IntegerOverflow,
        ),
        (Value::Int(1_000_000), ErrorKind::TraversalDepthExceeded),
    ] {
        for spelling in [query.to_owned(), format!("/* same template */ {query}")] {
            let error = conn
                .query_with_params(&spelling, params(&[("n", n.clone())]))
                .unwrap_err();
            assert_syntax_kind(&error, kind);
        }
    }
    assert_syntax_kind(&conn.query(query).unwrap_err(), ErrorKind::ParameterMissing);
    assert_eq!(
        run_with_params(&mut conn, query, good).plan_cache(),
        PlanCacheOutcome::HitRawFastPath
    );
}

#[test]
fn a_parameter_bound_keeps_its_floor_refusal_without_the_opt_in() {
    let mut conn = common::fixtures::connection();
    let rendered = err_text(conn.query_with_params(
        "MATCH (:A)-[:R*1..$n]->(b) RETURN count(b) AS c",
        params(&[("n", Value::Int(2))]),
    ));
    assert!(rendered.contains("InvalidParameterUse"), "{rendered}");
    // Literals are unaffected by the gate.
    assert_eq!(
        scalar_one(&mut conn, "MATCH (:A)-[:R*1..2]->(b) RETURN count(b)"),
        Value::Int(0)
    );
}
