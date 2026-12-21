//! With a warm `PathScratch`, the benched paths P1 to P5 allocate nothing per document. A counting allocator counts
//! the allocations of the second pass over the documents.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use partiql_json::path::{compile, PathLimits, PathScratch};

struct Counting;

static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        System.alloc(layout)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout)
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        System.realloc(ptr, layout, new_size)
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

#[test]
fn a_warm_scratch_allocates_nothing_per_document() {
    let docs: Vec<_> = [
        r#"{"a":{"b":"x","n":3},"items":[{"sku":"A"},{"sku":"B"}],"xs":[1,7,9]}"#,
        r#"{"a":{"b":"y","n":4.25},"items":[{"sku":"C"}],"xs":[6.5e0,2]}"#,
        r#"{"a":[{"b":1},{"b":2}],"items":[],"xs":[]}"#,
    ]
    .iter()
    .map(|t| partiql_json::parse(t, false).unwrap())
    .collect();
    let limits = PathLimits::default();
    for path in [
        "lax $.a.b",
        "strict $.a.b",
        "lax $.items[*].sku",
        "lax $.xs ? (@ > 5)",
        "lax $.xs ? (@ > 5.25)",
        "lax $.a.n * 2 + 1",
    ] {
        let p = compile(path, &[]).unwrap();
        let bound = p.bind(&[]).unwrap();
        let mut scratch = PathScratch::new();
        let mut pass = || {
            for d in &docs {
                // A status, such as strict mode's 2203A, is an answer too.
                let _ = p
                    .evaluate(&bound, &mut scratch, d.view(), &[], &limits)
                    .map(|r| r.len());
            }
        };
        pass();
        let before = ALLOCATIONS.load(Ordering::Relaxed);
        pass();
        let after = ALLOCATIONS.load(Ordering::Relaxed);
        assert_eq!(after - before, 0, "{path} allocated on a warm scratch");
    }
}
