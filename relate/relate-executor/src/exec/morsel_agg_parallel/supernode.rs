use std::ops::Range;
use std::sync::atomic::Ordering;

use relate_core::tokens::WorkspaceCharge;
use relate_core::{RelId, Result};
use relate_ir::Direction;
use relate_planner::DegreeDir;

use super::{into_partial, merge_partial_sink, AggSpec, AggregateSink};
use crate::ctx::ExecCtx;
use crate::eval::bytecode::BATCH_ROWS;
use crate::exec::kernels::matcher::Chain;
use crate::exec::morsel_node_filter::PreparedNodeFilter;
use crate::exec::morsel_pipeline::PipelineRunner;
use crate::exec::parallel;
use crate::pattern_walk::CandidateStream;

const MIN_DEGREE: usize = 16 * BATCH_ROWS;
const MAX_DEGREE: usize = 1024 * BATCH_ROWS;
const MAX_STARTS: usize = 4 * BATCH_ROWS;

fn lane_range(len: usize, lane: usize, lanes: usize) -> Range<usize> {
    let width = len / lanes;
    let extra = len % lanes;
    let start = width * lane + lane.min(extra);
    start..start + width + usize::from(lane < extra)
}

/// Split one expensive first hop of a plain count, before the ordinary
/// start-row dispatcher can bind that entire row to a worker.
#[inline(never)]
pub(super) fn try_run_count(
    ctx: ExecCtx<'_>,
    chain: &Chain<'_>,
    starts: &CandidateStream,
    per_worker: u64,
    sink: &mut AggregateSink<'_>,
) -> Result<Option<()>> {
    let (CandidateStream::Ids(starts), [first, _, ..]) = (starts, chain.hops.as_slice()) else {
        return Ok(None);
    };
    let start = chain.start.pattern;
    let [(label, _)] = start.labels.as_slice() else {
        return Ok(None);
    };
    let [(rel_type, _)] = first.rel.types.as_slice() else {
        return Ok(None);
    };
    if starts.is_empty()
        || starts.len() > MAX_STARTS
        || !start.has_static_labels()
        || chain.start.bytecode.is_some()
        || chain.cross_filters.iter().any(|f| f.max_slot() == 0)
        || first.expand_into.is_some()
        || !parallel::can_run_parallel(ctx.graph)
    {
        return Ok(None);
    }
    let degree_dir = match first.traverse {
        Direction::Outgoing => DegreeDir::Out,
        Direction::Incoming => DegreeDir::In,
        Direction::Both => return Ok(None),
    };
    let graph = ctx.graph.base();
    let Some(label_id) = label.with_str(|name| graph.interned_label_id(name)) else {
        return Ok(None);
    };
    let Some(type_id) = rel_type.with_str(|name| graph.rel_type_id(name)) else {
        return Ok(None);
    };
    // The histogram only decides whether to look. It is neither read at
    // the pinned timestamp nor used as a bound on the allocation.
    if graph
        .pattern_max_degree_by_id(label_id, type_id, degree_dir)
        .unwrap_or(0)
        < MIN_DEGREE as u64
    {
        return Ok(None);
    }

    ctx.graph.check_cancelled()?;
    let Some((hub, capacity)) = ({
        let guards = graph.adj_read_guards();
        starts
            .iter()
            .enumerate()
            .map(|(i, id)| (i, guards.typed_adj_len_ids(*id, first.traverse, &[type_id])))
            .max_by_key(|&(_, degree)| degree)
    }) else {
        return Ok(None);
    };
    if !(MIN_DEGREE..=MAX_DEGREE).contains(&capacity) {
        return Ok(None);
    }
    // The ledger can call a pool hook; reserve before taking the store guard.
    let Some(_charge) =
        WorkspaceCharge::try_retain_with(|| (capacity * std::mem::size_of::<RelId>()) as u64)
    else {
        return Ok(None);
    };
    let mut ids = Vec::with_capacity(capacity);
    if !graph.copy_directed_hop_ids_at(
        starts[hub],
        first.traverse,
        ctx.graph.snapshot_ts(),
        type_id,
        &mut ids,
    ) {
        return Ok(None);
    }
    if ids.len() < MIN_DEGREE {
        return Ok(None);
    }

    let batches = ids.len().div_ceil(BATCH_ROWS);
    parallel::run_lanes_parallel(
        ctx,
        batches,
        per_worker,
        (),
        |worker_ctx, lane, lanes, abort| {
            let mut runner = PipelineRunner::new(worker_ctx, chain)?;
            for hop in &mut runner.core.hops {
                if hop.pattern.has_static_labels() {
                    hop.filter.prefer_batched_labels();
                }
            }
            let mut start_filter = PreparedNodeFilter::prepare(worker_ctx, &chain.start)?;
            let mut sink = AggregateSink::new(
                worker_ctx.graph,
                chain,
                worker_ctx.params,
                Vec::new(),
                vec![AggSpec::CountStar],
                chain.hops.len() + 1,
            )?;
            let range = lane_range(batches, lane, lanes);
            let own_ids = &ids[range.start * BATCH_ROWS..(range.end * BATCH_ROWS).min(ids.len())];
            runner.execute_first_hop_span(
                starts[hub],
                own_ids,
                &mut start_filter,
                &mut sink,
                abort,
            )?;

            for rows in [&starts[..hub], &starts[hub + 1..]] {
                for batch in rows[lane_range(rows.len(), lane, lanes)].chunks(BATCH_ROWS) {
                    if abort.load(Ordering::Relaxed) {
                        return Ok(into_partial(sink));
                    }
                    worker_ctx.graph.cancel_tick()?;
                    runner.execute_batch(batch, &mut start_filter, None, &mut sink)?;
                }
            }
            Ok(into_partial(sink))
        },
        |_, partial| merge_partial_sink(sink, partial),
    )
}
