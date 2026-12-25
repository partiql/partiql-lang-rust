//! Opens the graph page in the user's browser.
//!
//! Other users of the computer can read the arguments of a process, so the address, which has the
//! page's token, is never one. macOS gets a script on standard input. Other systems get the path
//! of a file that only this user can read and that leads to the address.

use std::io::Write;
use std::process::{Child, Command, Stdio};
use std::thread::{sleep, Builder};
use std::time::{Duration, Instant};

#[cfg(not(target_os = "macos"))]
use std::{env::temp_dir, fs, fs::OpenOptions, path::PathBuf};

#[cfg(not(target_os = "macos"))]
use super::server::secret;

/// How long to wait for the command that opens the browser to fail.
const FAILS_WITHIN: Duration = Duration::from_secs(1);
const POLL: Duration = Duration::from_millis(20);
const FAILED: &str = "no browser opened";

/// What is left of opening the page: the file that leads to it, removed when this is dropped.
pub(super) struct Opener {
    #[cfg(not(target_os = "macos"))]
    file: PathBuf,
}

impl Opener {
    #[cfg(target_os = "macos")]
    pub(super) fn open(url: &str) -> Result<Opener, String> {
        let mut child = start(Command::new("osascript").arg("-").stdin(Stdio::piped()))?;
        if let Some(mut script) = child.stdin.take() {
            // The address has only digits, dots, a colon, slashes and hexadecimal digits
            let _ = write!(script, "open location \"{url}\"");
        }
        check(child).map(|()| Opener {})
    }

    #[cfg(not(target_os = "macos"))]
    pub(super) fn open(url: &str) -> Result<Opener, String> {
        let file = temp_dir().join(format!("pqlite-graph-{}.html", secret()?));
        let mut options = OpenOptions::new();
        // Not an existing file, nor through a link that another user made
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let failed = |e: std::io::Error| format!("{FAILED}: {e}");
        let mut page = options.open(&file).map_err(failed)?;
        let opener = Opener { file };
        write!(
            page,
            "<!doctype html><meta charset=\"utf-8\"><title>pqlite</title>\
             <meta http-equiv=\"refresh\" content=\"0;url={url}\">"
        )
        .map_err(failed)?;
        drop(page);
        let mut command = if cfg!(windows) {
            Command::new("explorer")
        } else {
            Command::new("xdg-open")
        };
        let child = start(command.arg(&opener.file).stdin(Stdio::null()))?;
        // Explorer's exit code is not 0 even when it opens the file
        if cfg!(windows) {
            reap(child);
            return Ok(opener);
        }
        check(child).map(|()| opener)
    }
}

#[cfg(not(target_os = "macos"))]
impl Drop for Opener {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.file);
    }
}

/// Starts `command` with no way to write to the shell's terminal.
fn start(command: &mut Command) -> Result<Child, String> {
    let command = command.stdout(Stdio::null()).stderr(Stdio::null());
    command.spawn().map_err(|e| format!("{FAILED}: {e}"))
}

/// Waits a moment for `child` to fail. One that is still running then has opened the browser.
fn check(mut child: Child) -> Result<(), String> {
    let started = Instant::now();
    while started.elapsed() < FAILS_WITHIN {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(_)) | Err(_) => return Err(FAILED.to_string()),
            Ok(None) => sleep(POLL),
        }
    }
    reap(child);
    Ok(())
}

/// Collects `child` when it ends, on a thread of its own.
fn reap(mut child: Child) {
    let _ = Builder::new().spawn(move || child.wait());
}
