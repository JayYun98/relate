//! Whole-population groups from maintained label sets (ADR-0589) or
//! relationship type counts. Both share the ordinary ordering and paging
//! over projected rows. Only label keys need a second grouping pass.

use relate_core::{NodeId, Result, Value};
use relate_ir::{Clause, Direction, Expr, PathPattern, Projection};
use relate_names::SmallName;

use crate::ctx::ExecCtx;
use crate::eval::{eval, named_call, unwrap_rel_type_expr};
use crate::graph::LabelSetCount;
use crate::row::Row;
use crate::store::empty_properties;

use super::order::order_on_columns;
use super::scope::Scope;
use super::shortcut_common::{
    finish_grouped_rows, grouped_row, is_node_count, match_return_pattern,
    whole_population_node_var, CountedGroups, GroupedPage,
};
use super::QueryResult;

/// The id every stand-in node carries. No key the recognizer admits reads a
/// node's id (a key depends on the node only through its label list), so
/// the value is never observed; a negative id cannot collide with a stored
/// node's.
const STAND_IN_NODE_ID: NodeId = -1;

enum GroupKeys<'a> {
    LabelSets {
        var: &'a SmallName,
        key_items: Vec<&'a Projection>,
    },
    RelTypes,
}

struct GroupShape<'a> {
    items: &'a [Projection],
    count_at: usize,
    keys: GroupKeys<'a>,
    page: GroupedPage<'a>,
}

/// `expr` is `labels(var)`.
fn is_labels_of(expr: &Expr, var: &SmallName) -> bool {
    matches!(named_call(expr, "labels", 1), Some([Expr::Variable(v)]) if v == var)
}

/// Whether `expr` is a key over `var`'s label list alone — the admitted
/// grammar, closed on purpose: `labels(n)`, `size(labels(n))`, a literal
/// subscript of `labels(n)`, a label predicate on `n`. Every key is
/// evaluated once per label set, which is the per-node answer exactly
/// when the key reads nothing but the label list.
fn is_label_key(expr: &Expr, var: &SmallName) -> bool {
    if is_labels_of(expr, var) {
        return true;
    }
    if let Some([arg]) = named_call(expr, "size", 1) {
        return is_labels_of(arg, var);
    }
    match expr {
        Expr::Subscript { expr, index } => {
            is_labels_of(expr, var) && matches!(**index, Expr::Int(_))
        }
        Expr::LabelPredicate { expr, .. } => matches!(&**expr, Expr::Variable(v) if v == var),
        _ => false,
    }
}

fn rel_type_key<'a>(
    pattern: &'a PathPattern,
    items: &[Projection],
) -> Option<(&'a SmallName, usize)> {
    let ([left, right], [rel]) = (&pattern.nodes[..], &pattern.rels[..]) else {
        return None;
    };
    if pattern.has_path_name()
        || pattern.is_shortest_path_function
        || !left.is_anonymous()
        || !right.is_anonymous()
        || !rel.is_plain_one_hop()
        || !rel.types.is_empty()
        || rel.type_expr.is_some()
        || !matches!(rel.direction, Direction::Outgoing | Direction::Incoming)
    {
        return None;
    }
    let var = rel.variable.as_ref()?;
    let [first, second] = items else {
        return None;
    };
    let (key, count_at) = match (&first.expr, &second.expr) {
        (Expr::CountStar, key) => (key, 0),
        (key, Expr::CountStar) => (key, 1),
        _ => return None,
    };
    if !matches!(unwrap_rel_type_expr(key)?, Expr::Variable(v) if v == var)
        || first.output_name(0) == second.output_name(1)
    {
        return None;
    }
    Some((var, count_at))
}

fn label_keys<'a>(var: &'a SmallName, items: &'a [Projection]) -> Option<(GroupKeys<'a>, usize)> {
    let mut counts = items
        .iter()
        .enumerate()
        .filter(|(_, p)| is_node_count(&p.expr, var))
        .map(|(i, _)| i);
    let count_at = counts.next()?;
    if counts.next().is_some() || items.len() == 1 {
        return None;
    }
    let mut key_items: Vec<&Projection> = Vec::with_capacity(items.len() - 1);
    for (i, p) in items.iter().enumerate() {
        if i == count_at {
            continue;
        }
        if !is_label_key(&p.expr, var) {
            return None;
        }
        key_items.push(p);
    }
    Some((GroupKeys::LabelSets { var, key_items }, count_at))
}

fn recognize_groups(clauses: &[Clause]) -> Option<GroupShape<'_>> {
    let pattern = match_return_pattern(clauses)?;
    let Clause::Return {
        distinct: false,
        group_by: None,
        items,
        order,
        skip,
        limit,
    } = &clauses[1]
    else {
        return None;
    };
    let (var, keys, count_at) = if let Some(var) = whole_population_node_var(pattern) {
        let (keys, count_at) = label_keys(var, items)?;
        (var, keys, count_at)
    } else {
        let (var, count_at) = rel_type_key(pattern, items)?;
        (var, GroupKeys::RelTypes, count_at)
    };
    let page_order = order_on_columns(order, items, var)?;
    Some(GroupShape {
        items,
        count_at,
        keys,
        page: GroupedPage {
            order: page_order,
            skip: skip.as_ref(),
            limit: limit.as_ref(),
        },
    })
}

/// Evaluate the keys once per label set and sum the counts per distinct
/// key tuple: the grouped rows (one per group, first-seen in the sets'
/// deterministic order), each carrying every output column.
fn group_label_sets(
    ctx: ExecCtx<'_>,
    var: &SmallName,
    key_items: &[&Projection],
    names: &[String],
    count_at: usize,
    sets: Vec<LabelSetCount>,
) -> Result<Vec<Row>> {
    let graph = ctx.graph;
    // ADR-0463: the clone of the set map and the group table are retained
    // containers, charged to the expression budget as they land — a paged
    // (SKIP/LIMIT) statement materializes the whole table before it pages,
    // exactly as the scan's aggregation does.
    let mut retained = graph.retain_bytes(0)?;
    for row in &sets {
        retained.add_bytes(graph, label_set_retained_bytes(row))?;
    }
    let mut groups = CountedGroups::new();
    let var_name = var.to_string();
    for (labels, count) in sets {
        let node = relate_core::Node::new(STAND_IN_NODE_ID, labels, empty_properties());
        let mut row = Row::new();
        row.insert(var_name.clone(), Value::from_node(node));
        let mut keys = Vec::with_capacity(key_items.len());
        for p in key_items {
            keys.push(eval(graph, &row, &p.expr, ctx.params)?);
        }
        groups.add(graph, &mut retained, keys, count)?;
    }
    // The one emission policy: the count in its `count_at` column, the
    // set's keys in the others — shortcut_common's row shape.
    groups.into_rows(graph, &mut retained, |keys, count| {
        grouped_row(names, count_at, keys, count)
    })
}

/// The retained bytes of one label-set row — the one statement of the
/// figure the exec aggregation charges for a label-set answer (ADR-0463):
/// the pair itself, its label-string buffer (a `Vec<String>` buffer —
/// `stride = size_of::<String>()`), and each string's own logical size
/// through the crate's one string-size spelling.
fn label_set_retained_bytes((labels, _): &LabelSetCount) -> u64 {
    (std::mem::size_of::<LabelSetCount>() as u64)
        .saturating_add(crate::workspace::buffer_bytes_saturating(
            labels.len(),
            std::mem::size_of::<String>() as u64,
        ))
        .saturating_add(
            labels
                .iter()
                .map(|l| relate_core::str_logical_bytes(l))
                .sum::<u64>(),
        )
}

pub(super) fn population_groups_result(
    ctx: ExecCtx<'_>,
    clauses: &[Clause],
    scope: Scope<'_>,
) -> Result<Option<QueryResult>> {
    let graph = ctx.graph;
    let Some(shape) = recognize_groups(clauses) else {
        return Ok(None);
    };
    let names = super::scope::projection_names(shape.items);
    let exact = || graph.sees_exact_base_stats();
    let grouped = match shape.keys {
        GroupKeys::LabelSets { var, key_items } => {
            let Some(sets) = graph.base().windowed_label_sets(exact) else {
                return Ok(None);
            };
            group_label_sets(ctx, var, &key_items, &names, shape.count_at, sets)?
        }
        GroupKeys::RelTypes => {
            let Some(counts) = graph.base().windowed_rel_type_counts(exact) else {
                return Ok(None);
            };
            let mut retained =
                graph.retain_bytes(std::mem::size_of_val(counts.as_slice()) as u64)?;
            let mut rows = Vec::with_capacity(counts.len());
            for (id, count) in counts {
                graph.check_cancelled()?;
                let key = Value::String(graph.base().rel_type_name(id));
                let row = grouped_row(&names, shape.count_at, vec![key], count);
                retained.add_row(graph, row.values())?;
                rows.push(row);
            }
            rows
        }
    };
    let result = finish_grouped_rows(ctx, clauses, shape.items, shape.page, grouped, scope)?;
    Ok(Some(result))
}
