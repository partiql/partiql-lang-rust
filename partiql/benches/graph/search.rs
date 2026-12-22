//! The path search benchmarks W2-B1 to W2-B4: `ANY SHORTEST` from one node, between 512 fixed
//! pairs and between one pair, and `ALL SHORTEST` between one pair, over the graphs of
//! [`super`]. Each counts its rows, checked against a breadth-first oracle.

use std::collections::VecDeque;

use super::{GenGraph, SplitMix64, Starts};

/// A search benchmark.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchQuery {
    /// W2-B1: `ANY SHORTEST` from the median-degree node to every node it reaches.
    AnyShortestMedian,
    /// W2-B1: the same from the maximum-degree node.
    AnyShortestMax,
    /// W2-B2: `ANY SHORTEST` between 512 fixed pairs with distinct sources.
    AnyShortestPairs,
    /// W2-B3: `ANY SHORTEST` between one fixed pair.
    AnyShortestPair,
    /// W2-B4: `ALL SHORTEST` between the pair of W2-B3.
    AllShortestPair,
    /// W2-B6a: W2-B1 from the median-degree node under TRAIL, with `*`.
    AnyShortestTrailStar,
    /// W2-B6b: the same with `+`, which can come back to the source.
    AnyShortestTrailPlus,
}

impl SearchQuery {
    pub const ALL: [SearchQuery; 7] = [
        SearchQuery::AnyShortestMedian,
        SearchQuery::AnyShortestMax,
        SearchQuery::AnyShortestPairs,
        SearchQuery::AnyShortestPair,
        SearchQuery::AllShortestPair,
        SearchQuery::AnyShortestTrailStar,
        SearchQuery::AnyShortestTrailPlus,
    ];

    /// The name used by the criterion suite.
    pub fn name(self) -> &'static str {
        match self {
            SearchQuery::AnyShortestMedian => "w2_b1_any_shortest_median",
            SearchQuery::AnyShortestMax => "w2_b1_any_shortest_max",
            SearchQuery::AnyShortestPairs => "w2_b2_any_shortest_512_pairs",
            SearchQuery::AnyShortestPair => "w2_b3_any_shortest_pair",
            SearchQuery::AllShortestPair => "w2_b4_all_shortest_pair",
            SearchQuery::AnyShortestTrailStar => "w2_b6a_any_shortest_trail_star",
            SearchQuery::AnyShortestTrailPlus => "w2_b6b_any_shortest_trail_plus",
        }
    }
}

/// The distance from `s` to each node, `None` where `s` does not reach it, and the number of
/// shortest paths to each.
pub fn bfs(graph: &GenGraph, adj: &[Vec<u32>], s: usize) -> (Vec<Option<u32>>, Vec<u128>) {
    let mut dist = vec![None; graph.nodes.len()];
    let mut paths = vec![0u128; graph.nodes.len()];
    dist[s] = Some(0);
    paths[s] = 1;
    let mut queue = VecDeque::from([s]);
    while let Some(n) = queue.pop_front() {
        let d = dist[n].expect("a reached node");
        for &k in &adj[n] {
            let m = graph.edges[k as usize].dst as usize;
            match dist[m] {
                None => {
                    dist[m] = Some(d + 1);
                    paths[m] = paths[n];
                    queue.push_back(m);
                }
                Some(dm) if dm == d + 1 => paths[m] = paths[m].saturating_add(paths[n]),
                _ => {}
            }
        }
    }
    (dist, paths)
}

/// The farthest node `s` reaches, the lowest id among the farthest, other than `s`.
fn farthest(dist: &[Option<u32>], s: usize) -> Option<usize> {
    let far = dist.iter().flatten().copied().max()?;
    (0..dist.len()).find(|&n| n != s && dist[n] == Some(far))
}

/// The fixed pairs of W2-B2 and W2-B3: sources with outgoing edges drawn with a pinned seed,
/// each with the farthest node it reaches.
pub fn pairs(graph: &GenGraph, adj: &[Vec<u32>], starts: Starts, count: usize) -> Vec<(u64, u64)> {
    let mut rng = SplitMix64::new(0x5EED_0512);
    let mut seen = vec![false; graph.nodes.len()];
    let mut pairs = vec![];
    // W2-B3's pair starts from the median-degree node.
    let mut first = Some(starts.median as usize);
    let mut tries = 0;
    while pairs.len() < count && tries < 100 * count {
        tries += 1;
        let s = first
            .take()
            .unwrap_or_else(|| rng.below(graph.nodes.len() as u64) as usize);
        if seen[s] || adj[s].is_empty() {
            continue;
        }
        seen[s] = true;
        let (dist, _) = bfs(graph, adj, s);
        if let Some(t) = farthest(&dist, s) {
            pairs.push((s as u64, t as u64));
        }
    }
    pairs
}

/// The PartiQL text of `query`, a count of rows, and its count from the oracle.
pub fn query(graph: &GenGraph, starts: Starts, query: SearchQuery) -> (String, u64) {
    let adj = graph.adjacency();
    let count = |pattern: &str| {
        format!("SELECT COUNT(*) AS n FROM GRAPH_TABLE (g MATCH {pattern} COLUMNS (1 AS k)) AS r")
    };
    match query {
        SearchQuery::AnyShortestMedian | SearchQuery::AnyShortestMax => {
            let s = if query == SearchQuery::AnyShortestMedian {
                starts.median
            } else {
                starts.max
            };
            let (dist, _) = bfs(graph, &adj, s as usize);
            let reached = dist.iter().flatten().count() as u64;
            (
                count(&format!("ANY SHORTEST (a WHERE a.id = {s}) -[:E]->* (b)")),
                reached,
            )
        }
        SearchQuery::AnyShortestPair | SearchQuery::AllShortestPair => {
            let (s, t) = pairs(graph, &adj, starts, 1)[0];
            let prefix = if query == SearchQuery::AnyShortestPair {
                "ANY SHORTEST"
            } else {
                "ALL SHORTEST"
            };
            let expected = if query == SearchQuery::AnyShortestPair {
                1
            } else {
                let (_, paths) = bfs(graph, &adj, s as usize);
                u64::try_from(paths[t as usize]).expect("a count that fits")
            };
            (
                count(&format!(
                    "{prefix} (a WHERE a.id = {s}) -[:E]->* (b WHERE b.id = {t})"
                )),
                expected,
            )
        }
        SearchQuery::AnyShortestTrailStar | SearchQuery::AnyShortestTrailPlus => {
            let s = starts.median as usize;
            let reached = if query == SearchQuery::AnyShortestTrailStar {
                bfs(graph, &adj, s).0.iter().flatten().count() as u64
            } else {
                // The nodes some path of one edge or more reaches: those the out-neighbors
                // of `s` reach.
                let mut seen = vec![false; graph.nodes.len()];
                for &k in &adj[s] {
                    let (dist, _) = bfs(graph, &adj, graph.edges[k as usize].dst as usize);
                    for (n, d) in dist.iter().enumerate() {
                        seen[n] |= d.is_some();
                    }
                }
                seen.iter().filter(|s| **s).count() as u64
            };
            let quant = if query == SearchQuery::AnyShortestTrailStar {
                "*"
            } else {
                "+"
            };
            (
                count(&format!(
                    "ANY SHORTEST TRAIL (a WHERE a.id = {s}) -[:E]->{quant} (b)"
                )),
                reached,
            )
        }
        SearchQuery::AnyShortestPairs => {
            let pairs = pairs(graph, &adj, starts, 512);
            let bag: Vec<String> = pairs
                .iter()
                .map(|(s, t)| format!("{{'s': {s}, 't': {t}}}"))
                .collect();
            let text = format!(
                "SELECT COUNT(*) AS n FROM <<{}>> AS p, GRAPH_TABLE (g MATCH ANY SHORTEST (a WHERE a.id = p.s) -[:E]->* (b WHERE b.id = p.t) COLUMNS (1 AS k)) AS r",
                bag.join(", ")
            );
            (text, pairs.len() as u64)
        }
    }
}

/// The search benchmarks that run at `edges` edges. The 512 pairs of W2-B2 are 512 searches,
/// each with its own scan for its source and target, so they run at 10k edges only.
pub fn runs(edges: usize) -> &'static [SearchQuery] {
    use SearchQuery as Q;
    match edges {
        e if e <= 10_000 => &Q::ALL,
        _ => &[
            Q::AnyShortestMedian,
            Q::AnyShortestMax,
            Q::AnyShortestPair,
            Q::AllShortestPair,
            Q::AnyShortestTrailStar,
            Q::AnyShortestTrailPlus,
        ],
    }
}

/// The `max_graph_bindings` of `query` at `edges` edges: a round number at least twice the
/// work it uses, and at least the default of 1,000,000, so that the benchmark's headroom check
/// (`used * 2 <= budget`) fails when the work grows by much.
///
/// The work, with the multi-source search: W2-B1 about 0.19M, 2.2M and 22M units at 10k, 100k
/// and 1M edges, and W2-B6a and W2-B6b about the same; W2-B3 and W2-B4 about 0.1M, 1.2M and
/// 12M. W2-B2 is 54M at 10k edges: 512
/// separate `GRAPH_TABLE` runs, each scanning all 1,000 nodes for its source and again for its
/// target, with a WHERE per node, about 106k units each.
pub fn budget(edges: usize, query: SearchQuery) -> usize {
    use SearchQuery as Q;
    match (edges, query) {
        (10_000, Q::AnyShortestPairs) => 150_000_000,
        (10_000, _) => 1_000_000,
        (100_000, Q::AnyShortestMedian | Q::AnyShortestMax) => 5_000_000,
        (100_000, Q::AnyShortestTrailStar | Q::AnyShortestTrailPlus) => 5_000_000,
        (100_000, _) => 3_000_000,
        (_, Q::AnyShortestMedian | Q::AnyShortestMax) => 50_000_000,
        (_, Q::AnyShortestTrailStar | Q::AnyShortestTrailPlus) => 50_000_000,
        _ => 30_000_000,
    }
}
