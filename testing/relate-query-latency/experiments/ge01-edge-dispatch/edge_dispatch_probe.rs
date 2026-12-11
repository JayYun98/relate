use std::{
    collections::BTreeMap,
    hint::black_box,
    mem::size_of,
    ops::Range,
    sync::{
        atomic::{AtomicBool, Ordering::Relaxed},
        mpsc::{channel, sync_channel},
    },
    thread,
    time::Instant,
};

const BATCH: usize = 1024;
const TS: u32 = 7;
const CAP: usize = 8 * 1024 * 1024;
type Id = u64;
type Pair = (Id, Id);
type Buffer = Box<[Id; BATCH]>;

#[derive(Clone, Copy)]
struct Rel {
    from: usize,
    to: usize,
    born: u32,
    dead: u32,
}

impl Rel {
    fn visible(self) -> bool {
        self.born <= TS && TS < self.dead
    }
}

struct Snapshot {
    head: Vec<Id>,
    tail: Vec<Vec<Id>>,
    rel: Vec<Rel>,
    pass: Vec<bool>,
    groups: Vec<Range<usize>>,
    batches: Vec<Range<usize>>,
    degree: usize,
    n_seeds: usize,
    distinct_endpoints: bool,
}

impl Snapshot {
    fn new(
        n_seeds: usize,
        mut head_by_seed: Vec<Vec<Id>>,
        tail: Vec<Vec<Id>>,
        rel: Vec<Rel>,
        pass: Vec<bool>,
    ) -> Self {
        let degree = head_by_seed.iter().map(Vec::len).max().unwrap_or(0);
        let mut head = Vec::new();
        let mut batches = Vec::new();
        let mut groups = Vec::new();
        let mut low_begin = 0;
        let close_low = |head_end: usize,
                         begin: &mut usize,
                         batches: &mut Vec<Range<usize>>,
                         groups: &mut Vec<Range<usize>>| {
            if *begin < head_end {
                let job = batches.len();
                batches.push(*begin..head_end);
                groups.push(job..job + 1);
                *begin = head_end;
            }
        };
        for ids in head_by_seed.drain(..) {
            if ids.len() > BATCH {
                close_low(head.len(), &mut low_begin, &mut batches, &mut groups);
                let job = batches.len();
                for block in ids.chunks(BATCH) {
                    let begin = head.len();
                    head.extend_from_slice(block);
                    batches.push(begin..head.len());
                }
                groups.push(job..batches.len());
                low_begin = head.len();
            } else {
                if head.len() - low_begin + ids.len() > BATCH {
                    close_low(head.len(), &mut low_begin, &mut batches, &mut groups);
                }
                head.extend(ids);
            }
        }
        close_low(head.len(), &mut low_begin, &mut batches, &mut groups);
        assert_eq!(batches.iter().map(|r| r.len()).sum::<usize>(), head.len());
        assert!(batches.iter().all(|r| r.len() > 0 && r.len() <= BATCH));
        Self {
            head,
            tail,
            rel,
            pass,
            groups,
            batches,
            degree,
            n_seeds,
            distinct_endpoints: true,
        }
    }

    fn regular(n: usize, n_seeds: usize, hub: bool) -> Self {
        assert!(n.is_power_of_two() && n % n_seeds == 0);
        let mut head = vec![Vec::new(); n_seeds];
        let mut tail = vec![Vec::new(); n_seeds + 2 * n];
        let mut rel = vec![
            Rel {
                from: 0,
                to: 0,
                born: 0,
                dead: 0
            };
            2 * n
        ];
        let pass = vec![true; tail.len()];
        for i in 0..n {
            let a = if hub { 0 } else { i / (n / n_seeds) };
            let b = n_seeds + (i.wrapping_mul(36689) % n);
            let c = b + n;
            let r = 2 * i;
            head[a].push(r as Id);
            tail[b].push((r + 1) as Id);
            rel[r] = Rel {
                from: a,
                to: b,
                born: 1,
                dead: u32::MAX,
            };
            rel[r + 1] = Rel {
                from: b,
                to: c,
                born: 1,
                dead: u32::MAX,
            };
        }
        Self::new(n_seeds, head, tail, rel, pass)
    }

    fn adversarial() -> Self {
        let rel = [
            (0, 0, 1, 9), // self-loop, may be walked twice only with a different ID
            (0, 0, 1, 9), // parallel self-loop
            (0, 1, 1, 9),
            (0, 1, 1, 9), // parallel edge
            (1, 2, 1, 9),
            (0, 2, 8, 9), // not born at snapshot
            (1, 0, 1, 7), // deleted exactly at snapshot
            (1, 1, 1, 9), // rejects at next-node predicate
        ]
        .into_iter()
        .map(|(from, to, born, dead)| Rel {
            from,
            to,
            born,
            dead,
        })
        .collect::<Vec<_>>();
        // Repeat the adversarial population across several handoff boundaries with
        // new identities; no duplicate physical IDs in adjacency.
        let len = rel.len();
        let copies = 400;
        let mut versions = Vec::new();
        let mut seeds = vec![Vec::new()];
        let mut tail = vec![Vec::new(); 1 + 2 * copies];
        let mut pass = vec![true; tail.len()];
        for i in 0..copies {
            let nodes = [0, 1 + 2 * i, 2 + 2 * i];
            pass[nodes[1]] = i % 2 == 0;
            for (j, r) in rel.iter().enumerate() {
                let id = (i * len + j) as Id;
                let current = Rel {
                    from: nodes[r.from],
                    to: nodes[r.to],
                    ..*r
                };
                versions.push(current);
                if current.from == 0 {
                    seeds[0].push(id);
                }
                tail[current.from].push(id);
            }
        }
        let mut graph = Self::new(1, seeds, tail, versions, pass);
        graph.distinct_endpoints = false;
        graph
    }

    // Index the raw relationship table independently of the input adjacency.
    fn oracle(&self) -> BTreeMap<Pair, u64> {
        let mut by_source = vec![Vec::new(); self.pass.len()];
        for (id, edge) in self.rel.iter().enumerate() {
            if edge.born <= TS && TS < edge.dead {
                by_source[edge.from].push((id as Id, edge.to));
            }
        }
        let mut found = BTreeMap::new();
        for (seed, outgoing) in by_source[..self.n_seeds].iter().enumerate() {
            for &(r, mid) in outgoing {
                for &(s, end) in &by_source[mid] {
                    if r != s && self.pass[end] && (!self.distinct_endpoints || seed != end) {
                        *found.entry((r, s)).or_default() += 1;
                    }
                }
            }
        }
        found
    }
}

#[derive(Default)]
struct Tally {
    count: u64,
    head: u64,
    tail: u64,
    reused: u64,
    batches: u64,
    copied_bytes: usize,
    copy_ns: u128,
    downstream_ns: u128,
    paths: BTreeMap<Pair, u64>,
}

impl Tally {
    fn walk<const TRACE: bool>(&mut self, g: &Snapshot, ids: &[Id], cancel: &AtomicBool) {
        if cancel.load(Relaxed) {
            return;
        }
        self.batches += 1;
        self.head += ids.len() as u64;
        let started = TRACE.then(Instant::now);
        // The pinned unbatched reader resolves under its guard in 32-ID blocks.
        for chunk in ids.chunks(32) {
            if cancel.load(Relaxed) {
                break;
            }
            let mut hops = [(0usize, 0u64); 32];
            let mut len = 0;
            for &id in chunk {
                let r = g.rel[id as usize];
                if r.visible() {
                    hops[len] = (r.to, id);
                    len += 1;
                }
            }
            for &(peer, first) in &hops[..len] {
                for &second in &g.tail[peer] {
                    self.tail += 1;
                    if first == second {
                        self.reused += 1;
                        continue;
                    }
                    let r = g.rel[second as usize];
                    if r.visible()
                        && g.pass[r.to]
                        && (!g.distinct_endpoints || g.rel[first as usize].from != r.to)
                    {
                        self.count += 1;
                        if TRACE {
                            *self.paths.entry((first, second)).or_default() += 1;
                        }
                    }
                }
            }
        }
        if let Some(started) = started {
            self.downstream_ns += started.elapsed().as_nanos();
        }
    }
}

enum Command {
    Row(Range<usize>),
    Edge(Buffer, usize),
    Span(Range<usize>, Option<usize>),
    End,
}

#[derive(Clone, Copy, Debug)]
enum Mode {
    Row,
    Edge,
    Span,
}

fn budget(g: &Snapshot, mode: Mode, threads: usize) -> usize {
    match mode {
        Mode::Edge => BATCH * size_of::<Id>() * threads,
        Mode::Span if g.degree > BATCH => BATCH * size_of::<Id>() * threads,
        _ if g.degree > BATCH => g.degree * size_of::<Id>(),
        _ => 0,
    }
}

type RunResult = Result<(Vec<Tally>, u128), &'static str>;
type Runner<'a> = dyn FnMut(Mode, usize, Option<usize>) -> RunResult + 'a;

fn with_pool<const TRACE: bool, T>(
    g: &Snapshot,
    threads: usize,
    f: impl FnOnce(&mut Runner<'_>) -> T,
) -> T {
    let cancel = AtomicBool::new(false);
    thread::scope(|scope| {
        let mut work = Vec::new();
        let mut recycle = Vec::new();
        let (report, reports) = channel();
        for _ in 0..threads {
            let (send, recv) = sync_channel(1);
            work.push(send);
            let (give, take) = sync_channel(1);
            recycle.push(take);
            let report = report.clone();
            let cancel = &cancel;
            scope.spawn(move || {
                let mut out = Tally::default();
                while let Ok(cmd) = recv.recv() {
                    match cmd {
                        Command::Edge(buf, len) => {
                            out.copied_bytes += len * size_of::<Id>();
                            out.walk::<TRACE>(g, &buf[..len], cancel);
                            give.send(buf).unwrap();
                        }
                        Command::Span(span, stop_after) => {
                            let mut buf = Box::new([0; BATCH]);
                            for idx in span {
                                if stop_after == Some(idx) {
                                    cancel.store(true, Relaxed);
                                }
                                if cancel.load(Relaxed) {
                                    break;
                                }
                                let batch = &g.batches[idx];
                                let start = TRACE.then(Instant::now);
                                buf[..batch.len()].copy_from_slice(&g.head[batch.clone()]);
                                if let Some(start) = start {
                                    out.copy_ns += start.elapsed().as_nanos();
                                }
                                out.copied_bytes += batch.len() * size_of::<Id>();
                                out.walk::<TRACE>(g, &buf[..batch.len()], cancel);
                            }
                        }
                        Command::Row(groups) => {
                            for group in &g.groups[groups] {
                                if cancel.load(Relaxed) {
                                    break;
                                }
                                if group.len() > 1 {
                                    let start = TRACE.then(Instant::now);
                                    let lo = g.batches[group.start].start;
                                    let hi = g.batches[group.end - 1].end;
                                    let ids = g.head[lo..hi].to_vec();
                                    if let Some(start) = start {
                                        out.copy_ns += start.elapsed().as_nanos();
                                    }
                                    out.copied_bytes += ids.len() * size_of::<Id>();
                                    for r in &g.batches[group.clone()] {
                                        out.walk::<TRACE>(
                                            g,
                                            &ids[(r.start - lo)..(r.end - lo)],
                                            cancel,
                                        );
                                    }
                                } else {
                                    out.walk::<TRACE>(
                                        g,
                                        &g.head[g.batches[group.start].clone()],
                                        cancel,
                                    );
                                }
                            }
                        }
                        Command::End => {
                            report.send(std::mem::take(&mut out)).unwrap();
                        }
                    }
                }
            });
        }

        let answer = f(&mut |mode, cap, stop_after| {
            if budget(g, mode, threads) > cap {
                return Err("workspace");
            }
            cancel.store(false, Relaxed);
            let mut copy_ns = 0;
            if matches!(mode, Mode::Edge) {
                let mut buffers: Vec<_> =
                    (0..threads).map(|_| Some(Box::new([0; BATCH]))).collect();
                for (idx, batch) in g.batches.iter().enumerate() {
                    if stop_after == Some(idx) {
                        cancel.store(true, Relaxed);
                        break;
                    }
                    let lane = idx % threads;
                    let mut buf = buffers[lane]
                        .take()
                        .unwrap_or_else(|| recycle[lane].recv().unwrap());
                    let start = TRACE.then(Instant::now);
                    buf[..batch.len()].copy_from_slice(&g.head[batch.clone()]);
                    if let Some(start) = start {
                        copy_ns += start.elapsed().as_nanos();
                    }
                    work[lane].send(Command::Edge(buf, batch.len())).unwrap();
                }
                for (lane, buf) in buffers.iter_mut().enumerate() {
                    if buf.is_none() {
                        *buf = Some(recycle[lane].recv().unwrap());
                    }
                }
            } else if matches!(mode, Mode::Span) && g.degree > BATCH {
                // Each lane consumes its range without any more work commands or
                // recycled buffer notifications. Put any remainder on early lanes.
                let n = g.batches.len();
                let mut begin = 0;
                for (i, tx) in work.iter().enumerate() {
                    let end = begin + n / threads + usize::from(i < n % threads);
                    if begin < end {
                        tx.send(Command::Span(begin..end, stop_after)).unwrap();
                    }
                    begin = end;
                }
            } else {
                for (i, tx) in work.iter().enumerate() {
                    let n = g.groups.len();
                    let groups = (n * i / threads)..(n * (i + 1) / threads);
                    tx.send(Command::Row(groups)).unwrap();
                }
            }
            for tx in &work {
                tx.send(Command::End).unwrap();
            }
            let out = (0..threads).map(|_| reports.recv().unwrap()).collect();
            if cancel.load(Relaxed) {
                return Err("cancelled");
            }
            Ok((out, copy_ns))
        });
        drop(work);
        answer
    })
}

fn paths(tallies: &[Tally]) -> BTreeMap<Pair, u64> {
    let mut out = BTreeMap::new();
    for t in tallies {
        for (&path, &n) in &t.paths {
            *out.entry(path).or_default() += n;
        }
    }
    out
}

fn check(t: &[Tally], g: &Snapshot, expected: u64, mode: Mode) {
    assert_eq!(t.iter().map(|x| x.count).sum::<u64>(), expected);
    assert_eq!(t.iter().map(|x| x.head).sum::<u64>(), g.head.len() as u64);
    assert_eq!(
        t.iter().map(|x| x.batches).sum::<u64>(),
        g.batches.len() as u64
    );
    let copy = matches!(mode, Mode::Edge) || g.degree > BATCH;
    assert_eq!(
        t.iter().map(|x| x.copied_bytes).sum::<usize>(),
        if copy {
            g.head.len() * size_of::<Id>()
        } else {
            0
        }
    );
}

fn dist(t: &[Tally], of: impl Fn(&Tally) -> u64) -> Vec<u64> {
    let mut a: Vec<_> = t.iter().map(of).collect();
    a.sort_unstable_by(|a, b| b.cmp(a));
    a
}

fn measure(name: &str, g: &Snapshot, expected: u64) {
    let oracle = g.oracle();
    assert_eq!(oracle.values().sum::<u64>(), expected);
    if name == "adversarial" {
        assert!(oracle.contains_key(&(0, 2)) && oracle.contains_key(&(1, 2)));
        assert!(!oracle.contains_key(&(0, 0)) && oracle.contains_key(&(0, 1)));
        assert!(oracle.contains_key(&(2, 4)) && oracle.contains_key(&(3, 4)));
        assert!(!oracle.contains_key(&(2, 6)) && !oracle.contains_key(&(10, 15)));
    }
    for threads in [1, 2, 4, 8] {
        with_pool::<true, _>(g, threads, |run| {
            for mode in [Mode::Row, Mode::Edge, Mode::Span] {
                let bound = budget(g, mode, threads);
                if bound > 0 {
                    assert_eq!(run(mode, bound - 1, None).err(), Some("workspace"));
                }
                if matches!(mode, Mode::Edge) || matches!(mode, Mode::Span) && g.degree > BATCH {
                    assert_eq!(run(mode, CAP, Some(0)).err(), Some("cancelled"));
                    if g.batches.len() > 1 {
                        assert_eq!(run(mode, CAP, Some(1)).err(), Some("cancelled"));
                    }
                }
                // The successful run also proves the same worker pool is reusable.
                let (t, copy_ns) = run(mode, bound, None).unwrap();
                check(&t, g, expected, mode);
                assert!(
                    paths(&t) == oracle,
                    "{name} {mode:?}/{threads}: relationship multiset"
                );
                let (commands, returns) = match mode {
                    Mode::Edge => (g.batches.len(), g.batches.len()),
                    Mode::Span if g.degree > BATCH => (threads.min(g.batches.len()), 0),
                    _ => (threads, 0),
                };
                println!(
                    concat!(
                        "{{\"phase\":\"trace\",\"case\":\"{}\",\"mode\":\"{:?}\",\"threads\":{},",
                        "\"count\":{},\"distinct_pairs\":{},\"head_by_lane_sorted\":{:?},",
                        "\"tail_by_lane_sorted\":{:?},\"workspace_bytes\":{},\"copied_bytes\":{},",
                        "\"copy_ns\":{},\"work_messages\":{},\"buffer_returns\":{}}}"
                    ),
                    name,
                    mode,
                    threads,
                    expected,
                    oracle.len(),
                    dist(&t, |x| x.head),
                    dist(&t, |x| x.tail),
                    bound,
                    t.iter().map(|x| x.copied_bytes).sum::<usize>(),
                    copy_ns + t.iter().map(|x| x.copy_ns).sum::<u128>(),
                    commands,
                    returns,
                );
            }
        });
    }
}

fn timing(name: &str, g: &Snapshot, rounds: usize, run_id: usize) {
    use Mode::*;
    let orders = [
        [Row, Edge, Span],
        [Span, Edge, Row],
        [Edge, Span, Row],
        [Row, Span, Edge],
        [Span, Row, Edge],
        [Edge, Row, Span],
    ];
    let mut samples = Vec::with_capacity(rounds * 3);
    with_pool::<false, _>(g, 4, |run| {
        for i in 0..(rounds + 21) {
            for mode in orders[(i + run_id) % orders.len()] {
                let start = Instant::now();
                let result = black_box(run(mode, CAP, None)).unwrap();
                let ns = start.elapsed().as_nanos();
                check(&result.0, g, g.head.len() as u64, mode);
                if i >= 21 {
                    samples.push((i - 21, mode, ns));
                }
            }
        }
    });
    for (round, mode, elapsed_ns) in samples {
        println!(
            "{{\"phase\":\"timing\",\"case\":\"{name}\",\"mode\":\"{mode:?}\",\"threads\":4,\"round\":{round},\"elapsed_ns\":{elapsed_ns}}}"
        );
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let phase = args.next().unwrap_or_default();
    if !matches!(phase.as_str(), "trace" | "timing") {
        eprintln!("Usage: edge_dispatch_probe trace | timing [rounds] [run-id]");
        std::process::exit(2);
    }
    let rounds: usize = args.next().map(|s| s.parse().unwrap()).unwrap_or(151);
    let run_id: usize = args.next().map(|s| s.parse().unwrap()).unwrap_or(0);
    assert!(rounds >= 5);
    let cases = [
        ("hub", 65536, 256, true),
        ("balanced", 65536, 256, false),
        ("large_hub", 262144, 1024, true),
        ("large_balanced", 262144, 1024, false),
        ("low_hub", 512, 256, true),
        ("low_balanced", 512, 256, false),
    ];
    for i in 0..cases.len() {
        let (name, n, seeds, hub) = cases[(i + run_id * 2) % cases.len()];
        let graph = Snapshot::regular(n, seeds, hub);
        if phase == "trace" {
            measure(name, &graph, n as u64);
        } else {
            timing(name, &graph, rounds, run_id);
        }
    }
    if phase == "trace" {
        measure("adversarial", &Snapshot::adversarial(), 960_400);
    }
}
