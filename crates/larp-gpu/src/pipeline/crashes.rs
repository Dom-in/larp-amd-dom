//! Pipelines the driver's shader compiler crashed on, left out at later
//! starts.
//!
//! A crash inside the driver's compiler (AMD's `amdxc64.dll` above all:
//! `0xC0000005`, exit -1073741819) ends the process at the same pipeline at
//! every start, a few seconds in once the pipelines before it come from the
//! cache. Until now the way out was to find its program by hand and name it
//! in `LARP_LEAVE_OUT` / `LARP_AMD_LEAVE_OUT`.
//!
//! The unhandled-exception report runs on the thread whose exception ends
//! the process, and a pipeline is compiled on one thread from beginning to
//! end. So each thread says, in a thread-local, which pipeline it is
//! compiling ([`compiling`]); when the process dies of a fault outside our
//! own code on a thread that is compiling ([`note_crash`]), that pipeline,
//! and only it, is appended to `compiler-crashes.txt` beside the pipeline
//! cache. Later starts read the file and leave those pipelines out
//! ([`left_out`]), and say so in the log.
//!
//! `LARP_COMPILER_CRASHES=0` turns both off (the file is kept);
//! `LARP_COMPILER_CRASHES=retry` empties it at the start, after a driver
//! update for instance. Deleting the file does the same.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

const FILE: &str = "compiler-crashes.txt";

thread_local! {
    /// The key and programs of the pipeline this thread is compiling.
    static CURRENT: RefCell<Option<(String, String)>> = const { RefCell::new(None) };
}

struct State {
    /// Pipeline key -> (its programs, where the compiler crashed).
    left_out: HashMap<String, (String, String)>,
    /// Open for appending, so the crash report writes without opening.
    file: Mutex<Option<File>>,
}

fn mode() -> &'static str {
    static MODE: OnceLock<String> = OnceLock::new();
    MODE.get_or_init(|| std::env::var("LARP_COMPILER_CRASHES").unwrap_or_default().trim().to_ascii_lowercase())
}

fn state() -> Option<&'static State> {
    static STATE: OnceLock<Option<State>> = OnceLock::new();
    STATE
        .get_or_init(|| {
            if matches!(mode(), "0" | "off" | "no" | "false") {
                return None;
            }
            let path: PathBuf = super::blobs::dir()?.join(FILE);
            if mode() == "retry" {
                let _ = std::fs::remove_file(&path);
                tracing::info!(file = %path.display(), "compiler crashes: record emptied (LARP_COMPILER_CRASHES=retry)");
            }
            let left_out = std::fs::read_to_string(&path).map(|t| parse(&t)).unwrap_or_default();
            if !left_out.is_empty() {
                for (key, (programs, location)) in &left_out {
                    tracing::warn!(
                        pipeline = %key,
                        programs = %programs,
                        crashed_at = %location,
                        "compiler crashes: left out, the driver's shader compiler crashed on it in an earlier run"
                    );
                }
                tracing::warn!(
                    count = left_out.len(),
                    file = %path.display(),
                    "compiler crashes: to try them again (a new driver), delete the file or set LARP_COMPILER_CRASHES=retry"
                );
            }
            let file = OpenOptions::new().create(true).append(true).open(&path).ok();
            Some(State { left_out, file: Mutex::new(file) })
        })
        .as_ref()
}

/// The record's lines: `key<TAB>programs<TAB>location`; others are skipped.
fn parse(text: &str) -> HashMap<String, (String, String)> {
    text.lines()
        .filter_map(|line| {
            let mut f = line.split('\t');
            let key = f.next()?.trim();
            let programs = f.next()?.trim();
            let location = f.next().unwrap_or("").trim();
            (!key.is_empty()).then(|| (key.to_owned(), (programs.to_owned(), location.to_owned())))
        })
        .collect()
}

/// Why the pipeline `key` is left out, if the compiler crashed on it before.
pub(super) fn left_out(key: &str) -> Option<&'static str> {
    state()?.left_out.contains_key(key).then_some(
        "the driver's shader compiler crashed on it in an earlier run (compiler-crashes.txt; LARP_COMPILER_CRASHES=retry)",
    )
}

/// Marks this thread as compiling pipeline `key` (of `programs`) until the
/// guard is dropped.
pub(super) fn compiling(key: &str, programs: impl FnOnce() -> String) -> Compiling {
    if state().is_some() {
        CURRENT.with(|c| *c.borrow_mut() = Some((key.to_owned(), programs())));
    }
    Compiling
}

pub(super) struct Compiling;

impl Drop for Compiling {
    fn drop(&mut self) {
        let _ = CURRENT.try_with(|c| c.borrow_mut().take());
    }
}

/// Whether a fault at `location` (`module+0xoffset`) is outside our own
/// code: a fault in larp's own code while compiling is ours to fix, not a
/// pipeline to leave out.
fn outside_ours(location: &str) -> bool {
    let module = location.split('+').next().unwrap_or("").to_ascii_lowercase();
    !module.is_empty() && !module.starts_with("0x") && !module.starts_with("larp")
}

/// See the module's comment. Runs while the process dies, on the faulting
/// thread: takes no lock another thread may hold for long, and does not
/// wait for one.
pub(super) fn note_crash(location: &str) {
    if !outside_ours(location) {
        return;
    }
    // Set only after `state()` was made (by [`compiling`]), so this never
    // makes it here.
    let Ok(Some((key, programs))) = CURRENT.try_with(|c| c.try_borrow().ok().and_then(|c| c.clone())) else {
        return;
    };
    let Some(state) = state() else { return };
    let Ok(mut file) = state.file.try_lock() else { return };
    if let Some(file) = file.as_mut() {
        let _ = writeln!(file, "{key}\t{programs}\t{location}");
        let _ = file.flush();
        eprintln!("larp: the driver's shader compiler crashed on pipeline {key} ({programs}); the next start leaves it out");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_lines() {
        let r = parse("k1\taaaa,bbbb\tamdxc64.dll+0x861b9f\n\nbroken\nk2\tcccc\n");
        assert_eq!(r.len(), 2);
        assert_eq!(r["k1"], ("aaaa,bbbb".to_owned(), "amdxc64.dll+0x861b9f".to_owned()));
        assert_eq!(r["k2"], ("cccc".to_owned(), String::new()));
        assert!(!r.contains_key("broken"));
    }

    #[test]
    fn only_faults_outside_larp_count() {
        assert!(outside_ours("amdxc64.dll+0x861b9f"));
        assert!(outside_ours("D3D12Core.dll+0x10af92"));
        assert!(outside_ours("nvwgf2umx.dll+0x1234"));
        assert!(!outside_ours("larp.exe+0x4d3266"));
        assert!(!outside_ours("0x7ff600001234"));
        assert!(!outside_ours(""));
    }
}
