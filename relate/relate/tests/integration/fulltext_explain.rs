//! Single-hit explanations compared with the public FULLTEXT ranking.
use crate::common::fixtures::connection;
use crate::common::rows::{assert_rejected, run};
use relate::Value;

fn docs() -> relate::Connection {
    let mut c = connection();
    run(
        &mut c,
        "CREATE (:Doc {title:'relate', body:'query'}), \
        (:Doc {title:'query', body:'relate'}), (:Other {title:'relate'})",
    );
    run(
        &mut c,
        "CREATE FULLTEXT INDEX ft FOR (n:Doc) ON EACH [n.title,n.body]",
    );
    c
}

fn float(value: &Value) -> f64 {
    let Value::Float(score) = value else {
        panic!("{value:?}")
    };
    *score
}

#[test]
fn swapped_fields_explain_the_two_to_one_ranking() {
    let mut c = docs();
    let rows = run(&mut c, "MATCH (n:Doc) SEARCH n IN \
        (FULLTEXT INDEX ft FOR 'title:relate^2 OR body:relate' LIMIT 2) SCORE AS ranked \
        CALL db.index.fulltext.explainNode('ft', 'title:relate^2 OR body:relate', n) \
        YIELD clause, field, term, tf, df, boost, fieldScore, contribution, score \
        RETURN n.title, clause, field, term, tf, df, boost, fieldScore, contribution, score, ranked \
        ORDER BY ranked DESC").rows;
    assert_eq!(rows.len(), 2);
    for (row, (title, clause, field, boost)) in rows
        .iter()
        .zip([("relate", 1, "title", 2.0), ("query", 2, "body", 1.0)])
    {
        assert_eq!(row[0].as_string(), Some(title));
        assert_eq!(row[1], Value::Int(clause));
        assert_eq!(row[2].as_string(), Some(field));
        assert_eq!(row[3].as_string(), Some("relate"));
        assert_eq!(
            row[4..7],
            [Value::Int(1), Value::Int(1), Value::Float(boost)]
        );
        assert!((float(&row[7]) - 0.31506690025452055).abs() < 1e-15);
        assert_eq!(float(&row[7]) * boost, float(&row[8]));
        assert_eq!(row[8], row[9]);
        assert_eq!(float(&row[9]).to_bits(), float(&row[10]).to_bits());
    }
}

#[test]
fn repeated_terms_keep_clause_ordinals_and_field_statistics() {
    let mut c = docs();
    run(
        &mut c,
        "CREATE (:Doc {title:'relate relate', body:'relate query'}), (:Doc {body:'relate'})",
    );
    let rows = run(
        &mut c,
        "MATCH (n:Doc) SEARCH n IN \
        (FULLTEXT INDEX ft FOR 'missing OR RELATE^1.7 OR title:relate' LIMIT 4) SCORE AS ranked \
        WITH n, ranked WHERE n.title = 'relate relate' \
        CALL db.index.fulltext.explainNode('ft','missing OR RELATE^1.7 OR title:relate', n) \
        YIELD clause, field, term, tf, df, boost, fieldScore, contribution, score \
        RETURN clause, field, term, tf, df, boost, fieldScore, contribution, score, ranked",
    )
    .rows;
    assert_eq!(rows.len(), 3);
    for (row, (clause, field, tf, df, boost)) in rows.iter().zip([
        (2, "title", 2, 2, 1.7),
        (2, "body", 1, 3, 1.7),
        (3, "title", 2, 2, 1.0),
    ]) {
        assert_eq!(row[0], Value::Int(clause));
        assert_eq!(row[1].as_string(), Some(field));
        assert_eq!(row[2].as_string(), Some("relate"));
        assert_eq!(
            row[3..6],
            [Value::Int(tf), Value::Int(df), Value::Float(boost)]
        );
        assert_eq!(float(&row[6]) * boost, float(&row[7]));
        assert_eq!(float(&row[8]).to_bits(), float(&row[9]).to_bits());
    }
    assert_eq!(
        (float(&rows[0][6]) + float(&rows[1][6])) * 1.7 + float(&rows[2][6]),
        float(&rows[0][8])
    );
}

#[test]
fn only_current_index_members_with_matches_have_rows() {
    let mut c = docs();
    let query = "MATCH (n) CALL db.index.fulltext.explainNode('ft','title:relate', n) \
                 YIELD score RETURN n.title, score";
    assert_eq!(run(&mut c, query).rows.len(), 1);
    c.begin().unwrap();
    run(
        &mut c,
        "MATCH (n:Doc {title:'relate'}) SET n.title = 'absent'",
    );
    assert!(run(&mut c, query).rows.is_empty());
    c.rollback().unwrap();
    assert_eq!(run(&mut c, query).rows.len(), 1);
    assert!(run(
        &mut c,
        "CALL db.index.fulltext.explainNode('ft','relate',null)"
    )
    .rows
    .is_empty());
}

#[test]
fn unsupported_shapes_are_errors_even_for_a_non_member() {
    let mut c = docs();
    for query in [
        "rel*",
        "relate~1",
        "\"relate query\"",
        "+relate",
        "foo AND bar",
        "foo NOT bar",
        "(foo OR bar)",
    ] {
        assert_rejected(&mut c, &format!("MATCH (n:Other) CALL db.index.fulltext.explainNode('ft','{query}',n) YIELD score RETURN score"), "exact");
    }
    run(
        &mut c,
        "CREATE FULLTEXT INDEX relFt FOR ()-[r:R]-() ON EACH [r.note]",
    );
    assert_rejected(&mut c, "MATCH (n:Doc) CALL db.index.fulltext.explainNode('relFt','relate',n) YIELD score RETURN score", "WrongIndexType");
    assert_rejected(
        &mut c,
        "CALL db.index.fulltext.explainNode('ft','relate',0)",
        "NODE",
    );
}

#[test]
fn the_index_analyzer_supplies_the_scored_term() {
    let mut c = connection();
    run(
        &mut c,
        "CREATE FULLTEXT INDEX en FOR (n:Doc) ON EACH [n.body] \
        OPTIONS {indexConfig: {`fulltext.analyzer`: 'english'}}",
    );
    run(&mut c, "CREATE (:Doc {body:'a refund was issued'})");
    let rows = run(
        &mut c,
        "MATCH (n:Doc) SEARCH n IN \
        (FULLTEXT INDEX en FOR 'refunds' LIMIT 1) SCORE AS ranked \
        CALL db.index.fulltext.explainNode('en', 'refunds', n) \
        YIELD term, score RETURN term, score, ranked",
    )
    .rows;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][0].as_string(), Some("refund"));
    assert_eq!(float(&rows[0][1]).to_bits(), float(&rows[0][2]).to_bits());
}

#[test]
fn a_large_explanation_obeys_the_expression_cap() {
    let mut c = crate::common::fixtures::expression_capped(64 << 10);
    run(
        &mut c,
        "CREATE FULLTEXT INDEX ft FOR (n:Doc) ON EACH [n.title]",
    );
    run(&mut c, "CREATE (:Doc {title:'relate'})");
    let query = |terms: &str| {
        format!(
            "MATCH (n:Doc) CALL db.index.fulltext.explainNode('ft','{terms}',n) \
        YIELD score RETURN count(score)"
        )
    };
    crate::common::rows::refused_expression_cap(&mut c, &query(&"relate ".repeat(512)));
    assert_eq!(run(&mut c, &query("relate")).rows[0][0], Value::Int(1));
}
