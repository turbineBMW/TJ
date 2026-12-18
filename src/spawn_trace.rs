//! Opt-in tracing of subprocesses TJ spawns directly (`TJ_TRACE_SPAWNS=1`).
//!
//! When unset (the default), every call returns immediately after an atomic/OnceLock check so it
//! adds zero overhead. When set, each spawn logs a single timestamped line to stderr naming the
//! TJ subsystem, binary, and arguments so battery captures can separate TJ-direct forks from
//! agent/terminal child processes.

use std::{ffi::OsStr, process::Command, sync::OnceLock, time::Instant};

fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("TJ_TRACE_SPAWNS").is_some_and(|v| !v.is_empty() && v != "0"))
}

fn epoch() -> Instant {
    static START: OnceLock<Instant> = OnceLock::new();
    *START.get_or_init(Instant::now)
}

/// Format a spawn trace line for `source`, `program`, and `args`.
fn format_line(
    elapsed_ms: u128,
    source: &str,
    program: &OsStr,
    args: impl Iterator<Item = impl AsRef<OsStr>>,
) -> String {
    let mut line = format!("tj-spawn: [+{elapsed_ms}ms] {source}: {}", program.to_string_lossy());
    for arg in args {
        line.push(' ');
        let s = arg.as_ref().to_string_lossy();
        if s.len() > 80 {
            let truncated: String = s.chars().take(77).collect();
            line.push_str(&truncated);
            line.push_str("...");
        } else {
            line.push_str(&s);
        }
    }
    line
}

/// Record a direct subprocess spawn from a `Command` when `TJ_TRACE_SPAWNS` is enabled.
pub fn record_cmd(source: &str, cmd: &Command) {
    if !enabled() {
        return;
    }
    let elapsed_ms = epoch().elapsed().as_millis();
    eprintln!("{}", format_line(elapsed_ms, source, cmd.get_program(), cmd.get_args()));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_line_includes_source_program_and_truncates_long_args() {
        let long = "a".repeat(120);
        let line =
            format_line(42, "github::run_gh", OsStr::new("/usr/bin/gh"), ["pr", "view", long.as_str()].into_iter());
        assert!(line.starts_with("tj-spawn: [+42ms] github::run_gh: /usr/bin/gh pr view "));
        assert!(line.ends_with("..."));
        assert!(line.len() < 160);
    }
}
