//! Notices when an agent's CLI is updated or replaced while TJ runs, so what TJ read from the old
//! one (its model list, above all) is read again.
//!
//! Nothing is asked of the CLIs themselves: the installed file is found the way TJ starts it and
//! compared with the one seen before.

use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

use crate::agent::{AgentKind, acp, claude};

/// How often the installed CLIs are looked at (also done whenever the window gets the focus).
pub const CHECK_EVERY: Duration = Duration::from_secs(5 * 60);

/// Model lists are read again after this long even with the same CLIs: the services behind them
/// add models too.
pub const REFRESH_EVERY: Duration = Duration::from_secs(24 * 60 * 60);

/// One installed file. The change time and inode tell apart what a modification time doesn't:
/// npm gives every file it unpacks the same one.
#[derive(Clone, Debug, PartialEq)]
pub struct Installed {
    file: PathBuf,
    inode: u64,
    changed: (i64, i64),
    size: u64,
}

impl Installed {
    fn at(path: &Path) -> Option<Self> {
        use std::os::unix::fs::MetadataExt as _;
        let file = path.canonicalize().ok()?;
        let meta = file.metadata().ok()?;
        Some(Self { inode: meta.ino(), changed: (meta.ctime(), meta.ctime_nsec()), size: meta.len(), file })
    }
}

/// The CLIs of the agents TJ supports, as installed now.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Harnesses {
    pub claude: Option<Installed>,
    pub codex: Option<Installed>,
    pub codex_acp: Option<Installed>,
    pub agy: Option<Installed>,
}

impl Harnesses {
    /// Find them. Blocking: a CLI installed with mise is looked up by running `mise which`.
    pub fn detect() -> Self {
        let home = crate::store::home_dir();
        let path = std::env::var_os("PATH").unwrap_or_default();
        let find = |name: &str| locate(name, &path, |name| mise_which(name, &home)).and_then(|p| Installed::at(&p));
        let codex = std::env::var_os("CODEX_PATH").filter(|p| !p.is_empty()).map(PathBuf::from);
        Self {
            claude: claude::refresh_claude_binary().ok().and_then(|binary| match binary.is_absolute() {
                true => Installed::at(&binary),
                false => find("claude"),
            }),
            codex: match codex {
                Some(cli) if cli.is_absolute() => Installed::at(&cli),
                Some(cli) => cli.to_str().and_then(find),
                None => find("codex"),
            },
            codex_acp: find("codex-acp"),
            agy: find("agy"),
        }
    }

    /// Take in what is installed now, and say which agents' CLIs changed. One that can't be found
    /// keeps its last known file: an update in progress or a failed lookup isn't a new version.
    pub fn update(&mut self, found: Self) -> Vec<AgentKind> {
        fn take(known: &mut Option<Installed>, found: Option<Installed>) -> bool {
            let changed = matches!((&*known, &found), (Some(old), Some(new)) if old != new);
            if found.is_some() {
                *known = found;
            }
            changed
        }
        let claude = take(&mut self.claude, found.claude);
        // Threads run the adapter and the adapter runs the CLI, so either one can bring new models.
        let codex = take(&mut self.codex, found.codex) | take(&mut self.codex_acp, found.codex_acp);
        let agy = take(&mut self.agy, found.agy);
        [(claude, AgentKind::Claude), (codex, AgentKind::Codex), (agy, AgentKind::Antigravity)]
            .into_iter()
            .filter_map(|(changed, agent)| changed.then_some(agent))
            .collect()
    }
}

/// The file `name` runs. mise's shims and launchers never change with the version, so those are
/// looked through; so is Omarchy's account dispatcher, which only passes the call on.
fn locate(name: &str, path: &OsStr, mise_which: impl FnOnce(&str) -> Option<PathBuf>) -> Option<PathBuf> {
    if claude::uses_mise_launcher(name, std::env::split_paths(path)) {
        return mise_which(name);
    }
    let dirs = std::env::split_paths(path).filter(|dir| !claude::is_account_dispatcher(dir));
    acp::executable_on_path(name, &std::env::join_paths(dirs).ok()?)
}

/// Run outside any project, whose own mise.toml could name another version.
fn mise_which(name: &str, home: &Path) -> Option<PathBuf> {
    let mut cmd = Command::new("mise");
    cmd.args(["which", name]).current_dir(home).stdin(Stdio::null());
    crate::spawn_trace::record_cmd("harness::mise_which", &cmd);
    let output = cmd.output().ok()?;
    let file = PathBuf::from(std::str::from_utf8(&output.stdout).ok()?.trim());
    (output.status.success() && file.is_absolute()).then_some(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn executable(path: &Path, text: &str) {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn a_replaced_or_repointed_cli_is_a_change() {
        let dir = tempfile::tempdir().unwrap();
        let (old, new, link) = (dir.path().join("1/agy"), dir.path().join("2/agy"), dir.path().join("agy"));
        executable(&old, "same");
        executable(&new, "same");
        std::os::unix::fs::symlink(&old, &link).unwrap();
        let first = Installed::at(&link).unwrap();
        assert_eq!(Installed::at(&link).unwrap(), first);
        // As mise and Claude's installer update: `latest` points at another version.
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&new, &link).unwrap();
        let second = Installed::at(&link).unwrap();
        assert_ne!(second, first);
        // As a package manager does: a new file is moved over the old one.
        executable(&dir.path().join("agy.new"), "same");
        std::fs::rename(dir.path().join("agy.new"), &new).unwrap();
        assert_ne!(Installed::at(&link).unwrap(), second);
    }

    #[test]
    fn each_agent_is_reported_once_and_a_missing_cli_is_not_a_change() {
        let dir = tempfile::tempdir().unwrap();
        let installed = |name: &str| {
            let path = dir.path().join(name);
            executable(&path, name);
            Installed::at(&path)
        };
        let all = |v: &str| Harnesses {
            claude: installed(&format!("claude{v}")),
            codex: installed(&format!("codex{v}")),
            codex_acp: installed(&format!("codex-acp{v}")),
            agy: installed(&format!("agy{v}")),
        };
        let (one, two) = (all("1"), all("2"));
        let mut known = Harnesses::default();
        assert!(known.update(one.clone()).is_empty(), "the first look only takes note");
        assert!(known.update(one.clone()).is_empty());
        assert!(known.update(Harnesses::default()).is_empty());
        assert_eq!(known, one);
        assert_eq!(known.update(two.clone()), [AgentKind::Claude, AgentKind::Codex, AgentKind::Antigravity]);
        let adapter = Harnesses { codex_acp: one.codex_acp, ..two };
        assert_eq!(known.update(adapter), [AgentKind::Codex]);
    }

    #[test]
    fn mise_shims_and_the_account_dispatcher_are_looked_through() {
        let dir = tempfile::tempdir().unwrap();
        let (dispatcher, shims, bin) =
            (dir.path().join("omarchy/agent-accounts/bin"), dir.path().join("mise/shims"), dir.path().join("bin"));
        for d in [&dispatcher, &shims, &bin] {
            executable(&d.join("codex"), "#!/bin/sh\n");
        }
        let real = dir.path().join("installs/codex");
        let path = std::env::join_paths([&dispatcher, &shims]).unwrap();
        assert_eq!(locate("codex", &path, |_| Some(real.clone())), Some(real));
        let path = std::env::join_paths([&dispatcher, &bin]).unwrap();
        assert_eq!(locate("codex", &path, |_| panic!("not mise's")), Some(bin.join("codex")));
    }

    /// `cargo test installed_harnesses_are_found -- --ignored --nocapture`
    #[test]
    #[ignore = "looks at this machine's CLIs"]
    fn installed_harnesses_are_found() {
        let found = Harnesses::detect();
        println!("{found:#?}");
        assert_eq!(found, Harnesses::detect());
        assert!(found.claude.is_some());
    }
}
