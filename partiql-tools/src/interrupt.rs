//! Ctrl-C in the REPL: it stops the statement that runs, and the session goes on.
//!
//! The signal only sets a flag. Whatever produces rows reads the flag, so the statement ends with
//! an error as from any failed read: a write that has not committed rolls back, and no transaction
//! stays open. A second Ctrl-C before that ends the process, for a statement that reads no rows for
//! long. LMDB then drops the open write, as after a crash.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use partiql_vm::EngineError;

/// The exit code of a process that SIGINT ends.
const EXIT_CODE: i32 = 130;

/// Set only once a REPL listens, so other sessions never stop.
static STOP: OnceLock<Arc<AtomicBool>> = OnceLock::new();

/// Makes Ctrl-C stop the running statement from now on. A second call does nothing: with the handlers
/// there twice, the first Ctrl-C would end the process.
pub fn listen() -> std::io::Result<()> {
    let stop = Arc::default();
    if STOP.set(Arc::clone(&stop)).is_err() {
        return Ok(());
    }
    // The first handler runs first, so it sees the flag as the last Ctrl-C left it
    let sigint = signal_hook::consts::SIGINT;
    signal_hook::flag::register_conditional_shutdown(sigint, EXIT_CODE, Arc::clone(&stop))?;
    signal_hook::flag::register(sigint, stop)?;
    Ok(())
}

/// Whether Ctrl-C asked the running statement to stop.
pub fn requested() -> bool {
    STOP.get().is_some_and(|stop| stop.load(Ordering::Relaxed))
}

/// Forgets a Ctrl-C, before the next statement.
pub fn reset() {
    if let Some(stop) = STOP.get() {
        stop.store(false, Ordering::Relaxed);
    }
}

/// The text of the error of [`check`].
pub(crate) const INTERRUPTED: &str = "interrupted. The statement changed nothing";

/// An error if Ctrl-C asked the running statement to stop.
pub(crate) fn check() -> Result<(), EngineError> {
    match requested() {
        true => Err(EngineError::ReaderError(INTERRUPTED.to_string())),
        false => Ok(()),
    }
}
