//! DISTINCT and row-limit caps for MATCH expansion.

use std::collections::BTreeMap;
use std::ops::Bound;

use relate_core::{NodeId, RelId, Result, Value};
use relate_ir::{Clause, Direction, Expr, OrderItem, PathPattern, Projection};
use relate_names::SmallName;

use crate::distinct_set::DistinctSet;
use crate::eval::{eval, is_agg_expr, var_prop};
use crate::overlay::ExecGraph;
use crate::pattern_walk::{node_candidates_capped, Capped};
use crate::row::Row;

use super::order::resolve_page_bounds;
use super::order::window_capacity;
use super::sink::SinkProjection;

/// Stop MATCH once `RETURN/WITH DISTINCT … LIMIT n` has enough distinct keys.
/// OpenCypher does not specify which rows `LIMIT` keeps without `ORDER BY`.
pub(crate) struct DistinctLimitCap<'a> {
    items: &'a [Projection],
    params: &'a BTreeMap<String, Value>,
    seen: DistinctSet,
    want: usize,
}

impl DistinctLimitCap<'_> {
    fn full(&self) -> bool {
        self.seen.len() >= self.want
    }

    pub(crate) fn offer(&mut self, graph: &ExecGraph<'_>, row: &Row) -> Result<()> {
        if self.full() {
            return Ok(());
        }
        // The arity-1 keying (a one-column row is its value's key) lives in
        // `DistinctSet::insert_row` alone.
        let mut vals = Vec::with_capacity(self.items.len());
        for p in self.items {
            vals.push(eval(graph, row, &p.expr, self.params)?);
        }
        self.seen.insert_row(&vals)?;
        Ok(())
    }
}

/// The RETURN/WITH suffix fields every MATCH cap gate reads: the first
/// clause of the suffix, destructured once (`distinct_limit_cap`,
/// `ordered_limit_cap`, and `plain_limit_cap` each apply only their own
/// shape gates on top of this one parse — and the frontier matcher arm's
/// answer-shape decoder, exec/kernels/frontier_match.rs, reads the same parse).
pub(crate) struct ReturnWithSuffix<'a> {
    pub(crate) distinct: bool,
    /// CIP-236: an explicit GROUP BY changes what the clause projects
    /// (grouped rows, not one row per match), so a per-match cap no
    /// longer describes the output — every cap declines it.
    pub(crate) group_by: Option<&'a [Expr]>,
    pub(crate) items: &'a [Projection],
    pub(crate) order: &'a [OrderItem],
    pub(crate) skip: Option<&'a Expr>,
    pub(crate) limit: Option<&'a Expr>,
    pub(crate) where_clause: Option<&'a Expr>,
}

/// The first suffix clause as a `RETURN` or `WITH` (`None` for anything
/// else): the one parse every cap constructor reads its shape from.
pub(crate) fn return_with_suffix(clause: &Clause) -> Option<ReturnWithSuffix<'_>> {
    match clause {
        Clause::Return {
            distinct,
            group_by,
            items,
            order,
            skip,
            limit,
        } => Some(ReturnWithSuffix {
            distinct: *distinct,
            group_by: group_by.as_deref(),
            items,
            order,
            skip: skip.as_ref(),
            limit: limit.as_ref(),
            where_clause: None,
        }),
        Clause::With {
            distinct,
            group_by,
            items,
            order,
            skip,
            limit,
            where_clause,
            ..
        } => Some(ReturnWithSuffix {
            distinct: *distinct,
            group_by: group_by.as_deref(),
            items,
            order,
            skip: skip.as_ref(),
            limit: limit.as_ref(),
            where_clause: where_clause.as_ref(),
        }),
        _ => None,
    }
}

impl ReturnWithSuffix<'_> {
    /// Whether the clause carries a `*` or aggregate item — grouped
    /// output, not one row per match, which no per-match cap describes
    /// (CIP-236, the `group_by` note's rule for the inferred form).
    fn star_or_aggregate(&self) -> bool {
        self.items
            .iter()
            .any(|p| matches!(p.expr, Expr::Star) || is_agg_expr(&p.expr))
    }

    /// Whether the suffix's clause outputs one row per matched row — the
    /// per-match caps' shared fact: no explicit GROUP BY (grouped rows,
    /// CIP-236), no following WHERE (its filter re-filters rows the walk
    /// would have to produce whole), and no `*` or aggregate item
    /// (grouped output again). [`row_limit_cap`] and
    /// [`distinct_limit_cap`] both read this; each keeps only its own
    /// polarity and its own `ORDER BY`/`SKIP` gates.
    fn one_row_per_match(&self) -> bool {
        self.group_by.is_none() && self.where_clause.is_none() && !self.star_or_aggregate()
    }

    /// The row count the suffix's `SKIP s LIMIT n` truncates the clause's
    /// output to (`s + n`): the want both row-limit caps share. `None`
    /// when the suffix carries no `LIMIT` or the add overflows. Both
    /// bounds resolve through the one paging spelling
    /// ([`resolve_page_bounds`]; a missing `SKIP` defaults to 0), so the
    /// cap's bound errors are the projection's own. `distinct_limit_cap`
    /// reaches this only after declining any `SKIP`, so its want there is
    /// the bare `LIMIT` count.
    pub(crate) fn skip_limit_want(
        &self,
        graph: &ExecGraph<'_>,
        params: &BTreeMap<String, Value>,
    ) -> Result<Option<usize>> {
        if self.limit.is_none() {
            return Ok(None);
        }
        let bounds = resolve_page_bounds(graph, params, self.skip, self.limit)?;
        Ok(window_capacity(bounds.skip, bounds.limit))
    }
}

pub(crate) fn distinct_limit_cap<'a>(
    suffix: &'a [Clause],
    graph: &ExecGraph<'_>,
    params: &'a BTreeMap<String, Value>,
) -> Result<Option<DistinctLimitCap<'a>>> {
    let Some(clause) = suffix.first() else {
        return Ok(None);
    };
    let Some(s) = return_with_suffix(clause) else {
        return Ok(None);
    };
    if !s.distinct || !s.one_row_per_match() || !s.order.is_empty() || s.skip.is_some() {
        return Ok(None);
    }
    let Some(want) = s.skip_limit_want(graph, params)? else {
        return Ok(None);
    };
    Ok(Some(DistinctLimitCap {
        items: s.items,
        params,
        seen: DistinctSet::default(),
        want,
    }))
}

/// Stop MATCH once `SKIP+LIMIT` visible rows have been produced: the row
/// counter behind both limit caps. `Ordered`'s gate (an `ORDER BY r.ts
/// DESC LIMIT` whose walk order is the stored typed-chunk order,
/// ADR-0035) and `Plain`'s (an un-ordered `LIMIT`, below) construct it.
/// It counts every offered row: a `WHERE`-bearing walk the plain cap
/// rides runs the clause filter in its sink ahead of the count
/// (`match_clause`'s filter-only reduce, LABS-853), so a row the filter
/// drops is never offered.
pub(crate) struct RowLimitCap {
    want: usize,
    produced: usize,
}

impl RowLimitCap {
    fn full(&self) -> bool {
        self.produced >= self.want
    }
}

/// The adjacency copy checked before arming the cap. The walker must use
/// this anchor and this order even if a writer subsequently moves a hop.
pub(crate) struct OrderedHops {
    pub(super) anchor: NodeId,
    pub(super) ids: Vec<RelId>,
}

pub(crate) enum MatchCap<'a> {
    Distinct(DistinctLimitCap<'a>),
    Ordered(RowLimitCap, OrderedHops),
    Plain(RowLimitCap),
}

impl MatchCap<'_> {
    pub(crate) fn full(&self) -> bool {
        match self {
            MatchCap::Distinct(c) => c.full(),
            MatchCap::Ordered(c, _) | MatchCap::Plain(c) => c.full(),
        }
    }

    /// The plain cap's want — the row count the walk halts at — when this
    /// is a plain cap (the ladder's one yielding shape; ordered and
    /// distinct caps never yield, so they answer `None`). The contracted
    /// kernels read it as their rows-mode halt (LABS-990): the same
    /// count, the same prefix-contract-free semantics, spelled at the
    /// kernel's own final collection instead of the walker's sink. Its
    /// WHERE-exactness has a third end beside the two below: the
    /// kernels' compiled admissions are their WHERE (a conjunct outside
    /// the closed vocabulary declines the kernel), so only kept rows
    /// land and the count stays exact without a sink filter.
    pub(crate) fn plain_want(&self) -> Option<usize> {
        match self {
            MatchCap::Plain(c) => Some(c.want),
            MatchCap::Ordered(..) | MatchCap::Distinct(_) => None,
        }
    }

    pub(crate) fn offer(&mut self, graph: &ExecGraph<'_>, row: &Row) -> Result<()> {
        match self {
            MatchCap::Distinct(c) => c.offer(graph, row),
            MatchCap::Ordered(c, _) | MatchCap::Plain(c) => {
                if !c.full() {
                    c.produced += 1;
                }
                Ok(())
            }
        }
    }
}

pub(crate) fn rel_var_of_ts(expr: &Expr) -> Option<&SmallName> {
    var_prop(expr)
        .filter(|(_, key)| *key == "ts")
        .map(|(var, _)| var)
}

pub(crate) fn order_rel_ts_desc_var<'a>(
    order: &'a [relate_ir::OrderItem],
    items: &'a [Projection],
) -> Option<&'a SmallName> {
    let item = order.first()?;
    if order.len() != 1 || item.ascending {
        return None;
    }
    rel_var_of_ts(super::order_basis::resolve_projected_order_expr(
        &item.expr, items,
    )?)
}

fn ordered_expand_pattern(patterns: &[PathPattern], rel_var: &SmallName) -> bool {
    let [path] = patterns else { return false };
    let ([start, end], [rp]) = (path.nodes.as_slice(), path.rels.as_slice()) else {
        return false;
    };
    !path.needs_gpm()
        && rp.is_single_fixed_hop()
        && rp.types.len() == 1
        && rp.type_expr_is_single_static_type()
        && rp.direction != Direction::Both
        && rp.variable.as_ref() == Some(rel_var)
        && rp.properties.is_none()
        && end.is_unconstrained()
        && (start.variable.is_none() || start.variable != end.variable)
}

/// The decline vocabulary and the want-to-counter tail both row-limit
/// caps share (`ordered_limit_cap`'s and `plain_limit_cap`'s): the
/// DISTINCT decline (the distinct cap owns that shape) plus the
/// [`ReturnWithSuffix::one_row_per_match`] decline (grouped or re-filtered
/// output is not one row per match), then the want both resolve through
/// [`ReturnWithSuffix::skip_limit_want`], the decline of an empty want
/// (`LIMIT 0`: nothing to halt on), and the `RowLimitCap` counter
/// itself. Each cap function keeps only its own gates on top of this
/// one plumbing.
fn row_limit_cap(
    suffix: &ReturnWithSuffix<'_>,
    graph: &ExecGraph<'_>,
    params: &BTreeMap<String, Value>,
) -> Result<Option<RowLimitCap>> {
    if suffix.distinct || !suffix.one_row_per_match() {
        return Ok(None);
    }
    let Some(want) = suffix.skip_limit_want(graph, params)? else {
        return Ok(None);
    };
    if want == 0 {
        return Ok(None);
    }
    Ok(Some(RowLimitCap { want, produced: 0 }))
}

/// Only a single comparison on the sort key can be satisfied by seeking
/// the two streams. The original predicate still runs in the MATCH sink.
fn timestamp_ceiling(
    predicate: &Expr,
    var: &SmallName,
    params: &BTreeMap<String, Value>,
) -> Option<Bound<i64>> {
    let Expr::Binary { op, left, right } = predicate else {
        return None;
    };
    let (_, rhs, op) = relate_ir::orient(
        |e| (rel_var_of_ts(e) == Some(var)).then_some(()),
        left,
        right,
        *op,
    )?;
    let Value::Int(ts) = rhs.seek_value(params)? else {
        return None;
    };
    match op {
        relate_ir::BinaryOp::Lt => Some(Bound::Excluded(ts)),
        relate_ir::BinaryOp::Lte => Some(Bound::Included(ts)),
        _ => None,
    }
}

pub(crate) fn ordered_limit_cap(
    suffix: &[Clause],
    patterns: &[PathPattern],
    where_clause: Option<&Expr>,
    graph: &ExecGraph<'_>,
    params: &BTreeMap<String, Value>,
) -> Result<Option<(RowLimitCap, Bound<i64>)>> {
    if graph.has_write_overlay() || graph.has_property_defaults() {
        return Ok(None);
    }
    let Some(clause) = suffix.first() else {
        return Ok(None);
    };
    let Some(s) = return_with_suffix(clause) else {
        return Ok(None);
    };
    let Some(rel_var) = order_rel_ts_desc_var(s.order, s.items) else {
        return Ok(None);
    };
    if !ordered_expand_pattern(patterns, rel_var) {
        return Ok(None);
    }
    let path = &patterns[0];
    let mut extra = Vec::new();
    let safe_projection = s
        .items
        .iter()
        .all(|p| super::expr_safety::collect_safe_element_vars(&p.expr, rel_var, &mut extra))
        && extra.iter().all(|name| {
            path.nodes
                .iter()
                .any(|node| node.variable.as_ref() == Some(name))
        });
    let constant_start = match &path.nodes[0].properties {
        None => true,
        Some(Expr::Map(entries)) => entries.iter().all(|(_, v)| v.seek_value(params).is_some()),
        _ => false,
    };
    if !safe_projection || !constant_start {
        return Ok(None);
    }
    let ceiling = match where_clause {
        None => Bound::Unbounded,
        Some(predicate) => {
            let Some(bound) = timestamp_ceiling(predicate, rel_var, params) else {
                return Ok(None);
            };
            bound
        }
    };
    Ok(row_limit_cap(&s, graph, params)?.map(|cap| (cap, ceiling)))
}

/// A single input row is not a single expansion. Ask the actual start
/// funnel for at most one candidate and keep its id for the walk.
fn ordered_hops(
    graph: &ExecGraph<'_>,
    path: &PathPattern,
    row: &Row,
    params: &BTreeMap<String, Value>,
    want: usize,
    ceiling: Bound<i64>,
) -> Result<Option<OrderedHops>> {
    let rp = &path.rels[0];
    let epoch = graph.base().write_epoch_snapshot();
    if !graph.sees_exact_base_stats()
        || [rp.variable.as_ref(), path.nodes[1].variable.as_ref()]
            .into_iter()
            .flatten()
            .any(|v| row.get_name(v).is_some())
    {
        return Ok(None);
    }
    let Some(Capped::Within(ids)) =
        node_candidates_capped(graph, &path.nodes[0], row, params, &[], 1)?
    else {
        return Ok(None);
    };
    let [anchor] = ids.as_slice() else {
        return Ok(None);
    };
    let types = graph.rel_types_of(rp);
    let Some(tid) = types.ids().and_then(|mut ids| ids.next()) else {
        return Ok(None);
    };
    let ids = graph.base().integer_ts_hops(
        *anchor,
        rp.direction,
        tid,
        graph.snapshot_ts(),
        want,
        ceiling,
    );
    Ok(ids
        .filter(|_| graph.exact_degree_still_valid(epoch))
        .map(|ids| OrderedHops {
            anchor: *anchor,
            ids,
        }))
}

/// Stop MATCH once an un-ordered `RETURN/WITH … [SKIP s] LIMIT n` has
/// `SKIP+LIMIT` rows. LIMIT without ORDER BY keeps an unspecified prefix
/// — the engine's deterministic enumeration order, exactly the prefix the
/// ordinary projection's own truncation keeps — so halting the walk at
/// `SKIP+LIMIT` reproduces the same rows without enumerating the rest
/// (the QPP/GPM LIMIT pull-in: the walk's `Flow`-style halt, `gpm::emit`;
/// the classic walker's sink already halts on a full cap). A `WHERE` on
/// the MATCH itself does not decline (LABS-853, see [`match_limit_cap`]):
/// the walk's sink filters ahead of the count, so the counter moves only
/// on rows the eager build would keep and the halt still lands on the
/// eager prefix — the walk stops building rider rows the projection
/// would drop. This cap's own gate is the empty `ORDER BY` (ordered
/// truncation is `ordered_limit_cap`'s shape — the top rows of a sort
/// are not the walk's prefix); every other decline and the
/// want-to-counter tail are the shared [`row_limit_cap`].
fn plain_limit_cap(
    suffix: &[Clause],
    graph: &ExecGraph<'_>,
    params: &BTreeMap<String, Value>,
) -> Result<Option<RowLimitCap>> {
    let Some(clause) = suffix.first() else {
        return Ok(None);
    };
    let Some(s) = return_with_suffix(clause) else {
        return Ok(None);
    };
    if !s.order.is_empty() {
        return Ok(None);
    }
    row_limit_cap(&s, graph, params)
}

/// The one fact the clause filter's placement rides: `true` when the
/// walk's sink must run the WHERE — once per row, ahead of any cap's
/// count. The plain cap's count is exact only because this answers the
/// same way [`match_limit_cap`] arms (a `WHERE`-bearing MATCH arms the
/// plain cap and its sink filter together — the two ends of one policy,
/// stated here so they cannot drift). The contracted kernels are the
/// policy's third end, exact without a sink filter: their compiled
/// admissions are their WHERE (a conjunct outside the closed vocabulary
/// declines the kernel), so only kept rows land — see
/// [`MatchCap::plain_want`].
pub(crate) fn sink_filters_clause(
    projection: Option<&SinkProjection<'_>>,
    cap: Option<&MatchCap<'_>>,
    where_clause: Option<&Expr>,
) -> bool {
    projection.is_some() || (cap.is_some() && where_clause.is_some())
}

/// Order-independent caps. A clause filter runs ahead of the plain
/// counter in the sink; distinct still declines a filtered walk.
pub(crate) fn match_limit_cap<'a>(
    suffix: &'a [Clause],
    where_clause: Option<&Expr>,
    graph: &ExecGraph<'_>,
    params: &'a BTreeMap<String, Value>,
) -> Result<Option<MatchCap<'a>>> {
    if let Some(p) = plain_limit_cap(suffix, graph, params)? {
        return Ok(Some(MatchCap::Plain(p)));
    }
    if where_clause.is_some() {
        return Ok(None);
    }
    Ok(distinct_limit_cap(suffix, graph, params)?.map(MatchCap::Distinct))
}

pub(super) fn expansion_cap<'a>(
    suffix: &'a [Clause],
    patterns: &[PathPattern],
    where_clause: Option<&Expr>,
    graph: &ExecGraph<'_>,
    params: &'a BTreeMap<String, Value>,
    rows: &[Row],
) -> Result<Option<MatchCap<'a>>> {
    if let ([row], [path]) = (rows, patterns) {
        if let Some((cap, ceiling)) =
            ordered_limit_cap(suffix, patterns, where_clause, graph, params)?
        {
            if let Some(hops) = ordered_hops(graph, path, row, params, cap.want, ceiling)? {
                return Ok(Some(MatchCap::Ordered(cap, hops)));
            }
        }
    }
    match_limit_cap(suffix, where_clause, graph, params)
}
