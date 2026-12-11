use crate::common::{
    plan::{operators, plan, tree_metric},
    rows::{first_column_ints, run, run_with_params},
    values::{int, params},
};

#[test]
fn ascending_id_lower_bound_starts_near_the_page() {
    let mut c = crate::common::fixtures::connection();
    run(&mut c, "UNWIND range(0, 5999) AS i CREATE (:N {v: i})");
    run(&mut c, "MATCH (n) WHERE id(n) IN [4093, 4096] DELETE n");
    for predicate in [
        "id(n) > 4092",
        "$after < id(n)",
        "id(n) > $after",
        "id(n) >= 4093",
        "4093 <= id(n)",
    ] {
        let args = params(&[("after", int(4092))]);
        let query = format!("MATCH (n) WHERE {predicate} RETURN id(n) AS i ORDER BY id(n) LIMIT 5");
        let oracle = query.replace("ORDER BY id(n)", "ORDER BY id(n) + 0");
        let want = run_with_params(&mut c, &oracle, args.clone());
        let actual = run_with_params(&mut c, &format!("PROFILE {query}"), args);
        assert_eq!(first_column_ints(&actual), first_column_ints(&want));
        assert_eq!(first_column_ints(&actual), [4094, 4095, 4097, 4098, 4099]);
        assert!(operators(plan(&actual)).contains(&"AllNodesScan"));
        let reads = tree_metric(plan(&actual), |m| m.reads.node_reads);
        assert!(
            (5..=1024).contains(&reads),
            "{predicate}: {reads} node reads"
        );
    }
}

#[test]
fn id_page_preserves_boundary_and_parameter_semantics() {
    let mut c = crate::common::fixtures::connection();
    run(&mut c, "UNWIND range(0, 30) AS i CREATE (:N {v: i})");
    let query = "MATCH (n) WHERE id(n) > $after RETURN id(n) AS i ORDER BY id(n) SKIP 1 LIMIT 3";
    let oracle = query.replace("ORDER BY id(n)", "ORDER BY id(n) + 0");
    for val in [
        int(i64::MIN),
        int(-1),
        int(18),
        int(30),
        int(i64::MAX),
        relate::Value::Float(19.5),
        relate::Value::Null,
    ] {
        let args = params(&[("after", val)]);
        let actual = run_with_params(&mut c, query, args.clone());
        let oracle = run_with_params(&mut c, &oracle, args);
        assert_eq!(first_column_ints(&actual), first_column_ints(&oracle));
    }
}

#[test]
fn id_page_sees_own_writes_and_respects_a_pinned_snapshot() {
    let db = relate::Database::open(":memory:").unwrap();
    let mut writer = db.connect().unwrap();
    let mut reader = db.connect().unwrap();
    run(&mut writer, "UNWIND range(0, 30) AS i CREATE (:N {v: i})");
    reader.begin_read_only().unwrap();
    let page = "MATCH (n) WHERE id(n) >= 28 RETURN id(n) AS i ORDER BY id(n) LIMIT 5";
    assert_eq!(first_column_ints(&run(&mut reader, page)), [28, 29, 30]);
    writer.begin().unwrap();
    run(&mut writer, "MATCH (n) WHERE id(n) = 29 DELETE n");
    run(&mut writer, "CREATE (:N {v: 31})");
    assert_eq!(first_column_ints(&run(&mut writer, page)), [28, 30, 31]);
    writer.commit().unwrap();
    assert_eq!(first_column_ints(&run(&mut reader, page)), [28, 29, 30]);
    reader.commit().unwrap();
    assert_eq!(first_column_ints(&run(&mut reader, page)), [28, 30, 31]);
}
