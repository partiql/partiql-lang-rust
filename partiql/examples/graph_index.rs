//! B9 (target T2): the time to build the adjacency index of each benchmark graph, and the
//! bytes it keeps per adjacency entry.
//!
//! A counting allocator measures the bytes. It is in its own example so that it does not slow
//! the timed queries of `graph_bench`. A directed edge has two adjacency entries, one out and
//! one in.

#[path = "../benches/graph/mod.rs"]
mod graph;

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use graph::{GenGraph, SCALES};
use partiql_value::GraphIndex;

struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller's contract for `alloc` is passed on to `System`.
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            let live = LIVE.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
            PEAK.fetch_max(live, Ordering::Relaxed);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        // SAFETY: `ptr` was allocated by `alloc` above with `layout`.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

/// Measures the scales named on the command line, or all of them.
fn main() {
    let named: Vec<usize> = std::env::args()
        .skip(1)
        .map(|a| a.parse().expect("a number of edges"))
        .collect();
    for edges in SCALES
        .into_iter()
        .filter(|e| named.is_empty() || named.contains(e))
    {
        let simple = GenGraph::generate(edges).to_simple_graph();
        let entries = 2 * edges;
        let mut times = vec![];
        let mut kept = 0;
        let mut peak = 0;
        for _ in 0..11 {
            let before = LIVE.load(Ordering::Relaxed);
            PEAK.store(before, Ordering::Relaxed);
            let begin = Instant::now();
            let index = GraphIndex::build(&simple);
            times.push(begin.elapsed().as_secs_f64() * 1e3);
            kept = LIVE.load(Ordering::Relaxed) - before;
            peak = PEAK.load(Ordering::Relaxed) - before;
            drop(index);
        }
        times.sort_by(f64::total_cmp);
        println!(
            r#"{{"edges": {edges}, "build_ms_median": {:.3}, "build_ms_min": {:.3}, "kept_bytes": {kept}, "peak_bytes": {peak}, "bytes_per_entry": {:.2}}}"#,
            times[times.len() / 2],
            times[0],
            kept as f64 / entries as f64,
        );
    }
}
