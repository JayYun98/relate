//! Weighted shortest-path procedures over live CSR
//! adjacency slices, respecting MVCC snapshot visibility, write-scratch
//! overlays, `CancelToken`, and `WorkspaceCharge` memory accounting.

use std::cmp::Ordering as CmpOrdering;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};
use std::mem::size_of;

use relate_core::tokens::{workspace_accounting, WorkspaceCharge};
use relate_core::{Error, NodeId, Path, RelId, Result, Value};
use relate_ir::Direction;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::overlay::ExecGraph;
use crate::store::RelTypes;
use crate::workspace::{buffer_bytes_saturating, owned_heap};

/// Total-ordered finite non-negative `f64` wrapper for binary-heap Dijkstra.
#[derive(Clone, Copy, Debug)]
struct OrderedCost(f64);

impl PartialEq for OrderedCost {
    fn eq(&self, other: &Self) -> bool {
        self.0.total_cmp(&other.0).is_eq()
    }
}

impl Eq for OrderedCost {}

impl PartialOrd for OrderedCost {
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(other))
    }
}

impl Ord for OrderedCost {
    fn cmp(&self, other: &Self) -> CmpOrdering {
        self.0.total_cmp(&other.0)
    }
}

/// One parsed arm of APOC's `relTypesAndDirections` filter string
/// (e.g. `"ROAD>"`, `"<RAIL"`, `"KNOWS"`, `""`, or `"ROAD>|RAIL<"`).
struct HopFilter {
    dir: Direction,
    types: RelTypes,
}

fn parse_rel_filters(graph: &ExecGraph<'_>, spec: &str) -> Vec<HopFilter> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return vec![HopFilter {
            dir: Direction::Both,
            types: graph.rel_types::<&str>(&[]),
        }];
    }
    let mut filters = Vec::new();
    for raw_part in trimmed.split('|') {
        let part = raw_part.trim();
        if part.is_empty() {
            continue;
        }
        let (dir, type_str) = if let Some(rest) = part.strip_prefix('<') {
            if let Some(inner) = rest.strip_suffix('>') {
                (Direction::Both, inner.trim())
            } else {
                (Direction::Incoming, rest.trim())
            }
        } else if let Some(rest) = part.strip_suffix('>') {
            (Direction::Outgoing, rest.trim())
        } else {
            (Direction::Both, part)
        };
        let names: Vec<String> = if type_str.is_empty() {
            Vec::new()
        } else {
            vec![type_str.to_string()]
        };
        filters.push(HopFilter {
            dir,
            types: graph.rel_types(&names),
        });
    }
    if filters.is_empty() {
        filters.push(HopFilter {
            dir: Direction::Both,
            types: graph.rel_types::<&str>(&[]),
        });
    }
    filters
}

fn parse_optional_default_weight(name: &str, val: Option<&Value>) -> Result<Option<f64>> {
    match val {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Int(i)) => {
            let w = *i as f64;
            if w < 0.0 {
                return Err(Error::argument_error(format!(
                    "{name}: defaultWeight must be non-negative"
                )));
            }
            Ok(Some(w))
        }
        Some(Value::Float(f)) => {
            if f.is_nan() {
                // APOC treats NaN defaultWeight as "skip edges missing the weight property".
                return Ok(None);
            }
            if !f.is_finite() || *f < 0.0 {
                return Err(Error::argument_error(format!(
                    "{name}: defaultWeight must be a finite non-negative number"
                )));
            }
            Ok(Some(*f))
        }
        Some(_) => Err(Error::argument_error(format!(
            "{name}: defaultWeight must be a number or null"
        ))),
    }
}

fn edge_weight(
    name: &str,
    graph: &ExecGraph<'_>,
    rid: RelId,
    weight_prop: &str,
    default_weight: Option<f64>,
) -> Result<Option<f64>> {
    let raw = if weight_prop.is_empty() {
        None
    } else {
        graph.rel_prop(rid, weight_prop)
    };
    match raw {
        None | Some(Value::Null) => Ok(default_weight),
        Some(Value::Int(i)) => {
            let w = i as f64;
            if w < 0.0 {
                return Err(Error::argument_error(format!(
                    "{name}: negative edge weight {w} on property '{weight_prop}'"
                )));
            }
            Ok(Some(w))
        }
        Some(Value::Float(f)) => {
            if !f.is_finite() || f < 0.0 {
                return Err(Error::argument_error(format!(
                    "{name}: invalid edge weight {f} on property '{weight_prop}' (must be finite and non-negative)"
                )));
            }
            Ok(Some(f))
        }
        Some(_) => Err(Error::argument_error(format!(
            "{name}: edge property '{weight_prop}' must be numeric"
        ))),
    }
}

fn state_bytes(dist_len: usize, prev_len: usize, heap_len: usize) -> u64 {
    let dist_b = (dist_len as u64).saturating_mul(24);
    let prev_b = (prev_len as u64).saturating_mul(32);
    let heap_b = (heap_len as u64).saturating_mul(16);
    dist_b.saturating_add(prev_b).saturating_add(heap_b)
}

pub(super) fn weighted_rows(
    graph: &ExecGraph<'_>,
    name: &str,
    args: &BTreeMap<String, Value>,
) -> Result<Vec<BTreeMap<String, Value>>> {
    let k = match args.get("k") {
        None => None,
        Some(Value::Int(k @ 1..=64)) => Some(*k as usize),
        _ => {
            return Err(Error::argument_error(format!(
                "{name}: k must be an integer from 1 to 64"
            )))
        }
    };
    let start_id = match args.get("startNode") {
        Some(Value::Node(n)) => n.id,
        Some(Value::Null) | None => return Ok(Vec::new()),
        Some(_) => {
            return Err(Error::argument_error(format!(
                "{name}: startNode must be a NODE"
            )))
        }
    };
    let end_id = match args.get("endNode") {
        Some(Value::Node(n)) => n.id,
        Some(Value::Null) | None => return Ok(Vec::new()),
        Some(_) => {
            return Err(Error::argument_error(format!(
                "{name}: endNode must be a NODE"
            )))
        }
    };
    if !graph.node_exists(start_id) || !graph.node_exists(end_id) {
        return Ok(Vec::new());
    }

    let rel_spec = match args.get("relTypesAndDirections") {
        Some(Value::String(s)) => s.as_ref(),
        Some(Value::Null) | None => "",
        Some(_) => {
            return Err(Error::argument_error(format!(
                "{name}: relTypesAndDirections must be a STRING"
            )))
        }
    };
    let weight_prop = match args.get("weightPropertyName") {
        Some(Value::String(s)) => s.as_ref(),
        Some(Value::Null) | None => "",
        Some(_) => {
            return Err(Error::argument_error(format!(
                "{name}: weightPropertyName must be a STRING"
            )))
        }
    };
    let default_weight = parse_optional_default_weight(name, args.get("defaultWeight"))?;

    let search = Search {
        graph,
        name,
        end: end_id,
        filters: parse_rel_filters(graph, rel_spec),
        weight_prop,
        default_weight,
    };
    let Some(first) = search.shortest(start_id, 0.0, &[], &Exclusions::default(), k.is_some())?
    else {
        return Ok(Vec::new());
    };
    let mut routes = vec![first];
    if let Some(limit) = k {
        search.alternatives(&mut routes, limit)?;
    }
    let mut output = WorkspaceCharge::empty();
    routes
        .into_iter()
        .map(|route| search.row(route, &mut output))
        .collect()
}

struct Search<'a, 'g> {
    graph: &'a ExecGraph<'g>,
    name: &'a str,
    end: NodeId,
    filters: Vec<HopFilter>,
    weight_prop: &'a str,
    default_weight: Option<f64>,
}

#[derive(Clone, Copy)]
struct Step {
    from: NodeId,
    rel: RelId,
    cost_before: f64,
}

struct Route {
    steps: Vec<Step>,
    weight: f64,
    _charge: WorkspaceCharge,
}

#[derive(Default)]
struct Exclusions {
    nodes: FxHashSet<NodeId>,
    edges: FxHashSet<RelId>,
}

impl Search<'_, '_> {
    fn shortest(
        &self,
        start_id: NodeId,
        initial: f64,
        prefix: &[Step],
        excluded: &Exclusions,
        validate_reachable_weights: bool,
    ) -> Result<Option<Route>> {
        let graph = self.graph;
        let name = self.name;
        let account = workspace_accounting();
        let mut charge = WorkspaceCharge::empty();

        let mut dist: FxHashMap<NodeId, f64> = FxHashMap::default();
        let mut prev: FxHashMap<NodeId, (NodeId, RelId)> = FxHashMap::default();
        let mut heap: BinaryHeap<Reverse<(OrderedCost, NodeId)>> = BinaryHeap::new();

        dist.insert(start_id, initial);
        heap.push(Reverse((OrderedCost(initial), start_id)));
        if account {
            charge.resize(state_bytes(dist.len(), prev.len(), heap.capacity()))?;
        }

        let mut found_cost: Option<f64> = None;

        while let Some(Reverse((OrderedCost(cost), u))) = heap.pop() {
            graph.cancel_tick()?;
            if let Some(&best) = dist.get(&u) {
                if cost > best {
                    continue;
                }
            }
            if u == self.end {
                found_cost = Some(cost);
                if validate_reachable_weights && start_id != self.end {
                    continue;
                }
                break;
            }
            for filter in &self.filters {
                graph.cancel_tick()?;
                graph.try_for_each_hop_resolved(u, filter.dir, &filter.types, |rid, peer| {
                    graph.cancel_tick()?;
                    if peer == u || excluded.nodes.contains(&peer) || excluded.edges.contains(&rid)
                    {
                        return Ok(());
                    }
                    let Some(w) =
                        edge_weight(name, graph, rid, self.weight_prop, self.default_weight)?
                    else {
                        return Ok(());
                    };
                    let next_cost = cost + w;
                    if !next_cost.is_finite() {
                        return Err(Error::argument_error(format!(
                            "{name}: path weight overflowed f64"
                        )));
                    }
                    let improved = match dist.get(&peer) {
                        Some(&cur) => next_cost < cur,
                        None => true,
                    };
                    if improved {
                        dist.insert(peer, next_cost);
                        prev.insert(peer, (u, rid));
                        heap.push(Reverse((OrderedCost(next_cost), peer)));
                        if account {
                            charge.resize(state_bytes(dist.len(), prev.len(), heap.capacity()))?;
                        }
                    }
                    Ok(())
                })?;
            }
        }
        let Some(weight) = found_cost else {
            return Ok(None);
        };
        let mut cur = self.end;
        let route_bytes = |len| {
            buffer_bytes_saturating(len, size_of::<Step>() as u64)
                .saturating_add(size_of::<f64>() as u64)
        };
        let mut charge = WorkspaceCharge::retain_with(|| route_bytes(prefix.len() + 1))?;
        let mut steps = Vec::with_capacity(crate::memory::reserved_len(prefix.len() + 1));
        steps.extend_from_slice(prefix);
        while cur != start_id {
            graph.cancel_tick()?;
            let &(from, rel) = prev.get(&cur).ok_or_else(|| {
                Error::internal(format!(
                    "{name}: missing predecessor during path reconstruction"
                ))
            })?;
            if account && steps.len() == steps.capacity() {
                charge.resize(route_bytes(steps.len() + 1))?;
            }
            steps.push(Step {
                from,
                rel,
                cost_before: dist[&from],
            });
            cur = from;
        }
        steps[prefix.len()..].reverse();
        Ok(Some(Route {
            steps,
            weight,
            _charge: charge,
        }))
    }

    fn alternatives(&self, accepted: &mut Vec<Route>, limit: usize) -> Result<()> {
        let mut candidates: Vec<Route> = Vec::new();
        while accepted.len() < limit {
            let last = accepted
                .last()
                .expect("the first route starts Yen's search");
            let mut matching_prefix: Vec<_> = accepted.iter().collect();
            let mut excluded = Exclusions::default();
            let mut charge = WorkspaceCharge::empty();
            for (i, step) in last.steps.iter().enumerate() {
                self.graph.cancel_tick()?;
                excluded.edges.clear();
                matching_prefix.retain(|route| {
                    let rel = route.steps[i].rel;
                    excluded.edges.insert(rel);
                    rel == step.rel
                });
                charge.resize_with(|| {
                    (matching_prefix.capacity() * size_of::<&Route>()
                        + excluded.nodes.capacity() * (size_of::<NodeId>() + 1)
                        + excluded.edges.capacity() * (size_of::<RelId>() + 1))
                        as u64
                })?;
                let next = self.shortest(
                    step.from,
                    step.cost_before,
                    &last.steps[..i],
                    &excluded,
                    false,
                )?;
                excluded.nodes.insert(step.from);
                let Some(route) = next else {
                    continue;
                };
                let pos = candidates.partition_point(|other| other.weight <= route.weight);
                let remaining = limit - accepted.len();
                if pos >= remaining {
                    continue;
                }
                let mut duplicate = false;
                for other in &candidates[..pos] {
                    if other.weight == route.weight && other.steps.len() == route.steps.len() {
                        self.graph.cancel_ticks_n(route.steps.len())?;
                        if other
                            .steps
                            .iter()
                            .map(|s| s.rel)
                            .eq(route.steps.iter().map(|s| s.rel))
                        {
                            duplicate = true;
                            break;
                        }
                    }
                }
                if !duplicate {
                    candidates.insert(pos, route);
                    candidates.truncate(remaining);
                }
            }
            if candidates.is_empty() {
                break;
            }
            accepted.push(candidates.remove(0));
        }
        Ok(())
    }

    fn row(&self, route: Route, output: &mut WorkspaceCharge) -> Result<BTreeMap<String, Value>> {
        let mut nodes = Vec::with_capacity(route.steps.len() + 1);
        let mut rels = Vec::with_capacity(route.steps.len());
        for id in route.steps.iter().map(|s| s.from).chain([self.end]) {
            self.graph.cancel_tick()?;
            let node = self.graph.node(id).ok_or_else(|| {
                Error::internal(format!(
                    "{}: reached node missing from graph snapshot",
                    self.name
                ))
            })?;
            nodes.push(node);
        }
        for step in route.steps {
            self.graph.cancel_tick()?;
            let rel = self.graph.rel(step.rel).ok_or_else(|| {
                Error::internal(format!(
                    "{}: reached relationship missing from graph snapshot",
                    self.name
                ))
            })?;
            rels.push(rel);
        }
        let path = Value::from_path(Path { nodes, rels });
        if workspace_accounting() {
            output.grow(owned_heap(&path))?;
        }
        Ok(BTreeMap::from([
            ("path".into(), path),
            ("weight".into(), Value::Float(route.weight)),
        ]))
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod single_path_tests {
    use std::sync::Arc;

    use relate_core::Value;

    use crate::exec::test_support::{exec_autocommit, exec_cypher, Builder};

    fn weighted_graph() -> crate::graph::Graph {
        let b = Builder::new();
        let a = b.prop_node("a", &["City"], &[("name", Value::String("A".into()))]);
        let m = b.prop_node("m", &["City"], &[("name", Value::String("M".into()))]);
        let c = b.prop_node("c", &["City"], &[("name", Value::String("C".into()))]);
        let d = b.prop_node("d", &["City"], &[("name", Value::String("D".into()))]);
        // Direct expensive road A -> C (cost 10), cheaper 2-hop road A -> M -> C (1.5 + 2.0 = 3.5)
        b.rel(a, c, "ROAD", &[("cost", Value::Float(10.0))]);
        b.rel(a, m, "ROAD", &[("cost", Value::Float(1.5))]);
        b.rel(m, c, "ROAD", &[("cost", Value::Int(2))]);
        // Unweighted rail edge A -> C
        b.rel(a, c, "RAIL", &[]);
        // Reverse-only edge D -> A (cost 4.0)
        b.rel(d, a, "ROAD", &[("cost", Value::Float(4.0))]);
        b.done()
    }

    #[test]
    fn dijkstra_directed_reverse_undirected_and_default_weight() {
        let g = weighted_graph();

        // Directed: 2-hop path (3.5) beats direct edge (10.0)
        let r = exec_cypher(
            &g,
            "MATCH (s:City {name: 'A'}), (t:City {name: 'C'}) \
             CALL apoc.algo.dijkstra(s, t, 'ROAD>', 'cost') YIELD path, weight \
             RETURN [n IN nodes(path) | n.name] AS names, weight",
        );
        assert_eq!(
            r.rows,
            vec![vec![
                Value::List(Arc::new(vec![
                    Value::String("A".into()),
                    Value::String("M".into()),
                    Value::String("C".into()),
                ])),
                Value::Float(3.5),
            ]]
        );

        // Multi-type with defaultWeight: unweighted RAIL edge takes 1.0 and beats ROAD (3.5)
        let r_def = exec_cypher(
            &g,
            "MATCH (s:City {name: 'A'}), (t:City {name: 'C'}) \
             CALL apoc.algo.dijkstra(s, t, 'ROAD>|RAIL>', 'cost', 1.0) YIELD path, weight \
             RETURN length(path) AS hops, weight",
        );
        assert_eq!(r_def.rows, vec![vec![Value::Int(1), Value::Float(1.0)]]);

        // Unreachable in forward direction (A -> D has no outgoing path)
        let r_unreach = exec_cypher(
            &g,
            "MATCH (s:City {name: 'A'}), (t:City {name: 'D'}) \
             CALL apoc.algo.dijkstra(s, t, 'ROAD>', 'cost') YIELD path, weight \
             RETURN weight",
        );
        assert!(r_unreach.rows.is_empty());

        // Reverse direction (<ROAD) reaches D from A via D -> A (cost 4.0)
        let r_rev = exec_cypher(
            &g,
            "MATCH (s:City {name: 'A'}), (t:City {name: 'D'}) \
             CALL apoc.algo.dijkstra(s, t, '<ROAD', 'cost') YIELD weight \
             RETURN weight",
        );
        assert_eq!(r_rev.rows, vec![vec![Value::Float(4.0)]]);

        // Same start and end yields 0.0 weight and 0-length path
        let r_same = exec_cypher(
            &g,
            "MATCH (s:City {name: 'A'}) \
             CALL apoc.algo.dijkstra(s, s, 'ROAD>', 'cost') YIELD path, weight \
             RETURN length(path) AS hops, weight",
        );
        assert_eq!(r_same.rows, vec![vec![Value::Int(0), Value::Float(0.0)]]);
    }

    #[test]
    fn dijkstra_rejects_negative_edge_weight() {
        let b = Builder::new();
        let a = b.prop_node("a", &["City"], &[("name", Value::String("A".into()))]);
        let c = b.prop_node("c", &["City"], &[("name", Value::String("C".into()))]);
        b.rel(a, c, "ROAD", &[("cost", Value::Float(-1.0))]);
        let g = b.done();

        let Err(err) = exec_autocommit(
            &g,
            "MATCH (s:City {name: 'A'}), (t:City {name: 'C'}) \
             CALL apoc.algo.dijkstra(s, t, 'ROAD>', 'cost') YIELD weight RETURN weight",
        ) else {
            panic!("expected negative edge weight error");
        };
        assert!(
            err.to_string().contains("must be finite and non-negative"),
            "unexpected error: {err}"
        );
    }
}
