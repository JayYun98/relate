#!/usr/bin/env python3
"""Add PROFILE-only GE01 counters to the exact source in an isolated export."""
import argparse
from pathlib import Path

p = argparse.ArgumentParser(description=__doc__)
p.add_argument("source_export", type=Path)
d = p.parse_args().source_export.resolve()
assert d.name == "relate-ge01-f5c14bf4" and not (d / ".git").exists(), d
path = d / "relate/relate-executor/src/exec/morsel_pipeline.rs"
s = path.read_text()


def edit(before, after):
    global s
    assert s.count(before) == 1, before
    s = s.replace(before, after, 1)


edit("    tallies: WalkTallies,\n}", """    tallies: WalkTallies,
    ge01: Option<Ge01Trace>,
}

#[derive(Default, Debug)]
struct Ge01Hop {
    guarded_rows: u64,
    guarded_accepted: u64,
    supernode_rows: u64,
    unbatched_rows: u64,
    unbatched_visible: u64,
    unbatched_accepted: u64,
    unbatched_degree: u64,
    unbatched_ns: u128,
}

#[derive(Debug)]
struct Ge01Trace(Vec<Ge01Hop>);

impl Drop for Ge01Trace {
    fn drop(&mut self) {
        eprintln!("GE01 {:?} {:?}", std::thread::current().id(), self.0);
    }
}""")
edit("""        let (anchor, scan_dir, expected, _) =
            Self::resolve_row_hop(input, r, j, hop_dir, expand_into, |n, d| {""", """        let (anchor, scan_dir, expected, degree) =
            Self::resolve_row_hop(input, r, j, hop_dir, expand_into, |n, d| {""")
edit("""        ctx.graph
            .try_for_each_hop_resolved::<Error>(anchor, scan_dir, hop_types, |rid, peer| {
                ctx.graph.cancel_tick()?;""", """        let started = self.ge01.as_ref().map(|_| std::time::Instant::now());
        if let Some(trace) = self.ge01.as_mut() {
            trace.0[j].unbatched_rows += 1;
            trace.0[j].unbatched_degree += degree as u64;
        }
        let result = ctx.graph
            .try_for_each_hop_resolved::<Error>(anchor, scan_dir, hop_types, |rid, peer| {
                if let Some(trace) = self.ge01.as_mut() {
                    trace.0[j].unbatched_visible += 1;
                }
                ctx.graph.cancel_tick()?;""")
edit("""                if rest[0].is_full() || sink.remaining_want().is_some_and(|w| rest[0].len() >= w) {""", """                if let Some(trace) = self.ge01.as_mut() {
                    trace.0[j].unbatched_accepted += 1;
                }
                if rest[0].is_full() || sink.remaining_want().is_some_and(|w| rest[0].len() >= w) {""")
edit("""                Ok(())
            })
    }

    fn expand_stage(""", """                Ok(())
            });
        if let (Some(trace), Some(started)) = (self.ge01.as_mut(), started) {
            trace.0[j].unbatched_ns += started.elapsed().as_nanos();
        }
        result
    }

    fn expand_stage(""")
edit("""                        if deg > BATCH_ROWS {
                            supernode_row""", """                        if deg > BATCH_ROWS {
                            if let Some(trace) = self.ge01.as_mut() {
                                trace.0[j].supernode_rows += 1;
                            }
                            supernode_row""")
edit("""                        guards.for_each_hop_at(""", """                        if let Some(trace) = self.ge01.as_mut() {
                            trace.0[j].guarded_rows += 1;
                        }
                        guards.for_each_hop_at(""")
edit("""                                Self::push_hop_candidate(
                                    &self.tallies,
                                    input,
                                    &mut rest[0],
                                    r,
                                    j,
                                    expected_peer,
                                    rid,
                                    peer,
                                );""", """                                let accepted = Self::push_hop_candidate(
                                    &self.tallies,
                                    input,
                                    &mut rest[0],
                                    r,
                                    j,
                                    expected_peer,
                                    rid,
                                    peer,
                                );
                                if accepted {
                                    if let Some(trace) = self.ge01.as_mut() {
                                        trace.0[j].guarded_accepted += 1;
                                    }
                                }""")
edit("""                tallies: WalkTallies::default(),
            },
            stage_chunks,""", """                tallies: WalkTallies::default(),
                ge01: std::env::var_os("GE01_TRACE").map(|_| {
                    Ge01Trace((0..k).map(|_| Ge01Hop::default()).collect())
                }),
            },
            stage_chunks,""")
path.write_text(s)
