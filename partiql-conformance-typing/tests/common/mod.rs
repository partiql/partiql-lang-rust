//! Shared helpers for the integration tests.

/// Stack for tests that walk the golden plans. The deepest plans (the TPC-DS fixtures)
/// recurse through building, rendering and comparing more deeply than a test thread's
/// default 2 MiB allows in an unoptimized build on some platforms.
const PLAN_TEST_STACK: usize = 64 * 1024 * 1024;

/// Runs `f` on a thread with [`PLAN_TEST_STACK`], passing its panic on to the caller.
pub fn with_big_stack(f: fn()) {
    let handle = std::thread::Builder::new()
        .name("plan-test".to_string())
        .stack_size(PLAN_TEST_STACK)
        .spawn(f)
        .expect("spawn a test thread");
    if let Err(panic) = handle.join() {
        std::panic::resume_unwind(panic);
    }
}
