//! Local, project-specific commands and Git operations for the publication dialog.
//! All Git and filesystem operations run on the background executor.
use alacritty_terminal::tty::Shell;
use anyhow::{Context as _, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    os::unix::fs::MetadataExt as _,
    path::Path,
    process::{Command, Stdio},
};

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Commands {
    pub run: String,
    pub checks: String,
    pub setup: String,
    /// How to make and remove a worktree of the repository. Plain Git when empty; `None` until
    /// the user has saved a choice, so a script found in the repository can be suggested.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree_create: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree_remove: Option<String>,
}

impl Commands {
    pub fn suggested(root: &Path) -> Self {
        // Only TJ's own checkout has known commands. Never execute text read from a repo.
        if root == Path::new(env!("CARGO_MANIFEST_DIR")) {
            Self {
                run: "cargo run".into(),
                checks: "cargo fmt\ncargo clippy --all-targets -- -D warnings\ncargo test".into(),
                ..Self::default()
            }
        } else {
            Self::default()
        }
    }
    pub fn script(&self, job: Job) -> Option<String> {
        let command = match job {
            Job::Run => &self.run,
            Job::Checks => &self.checks,
            Job::Setup => &self.setup,
        };
        let lines: Vec<_> = command.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).collect();
        if lines.is_empty() {
            return None;
        }
        // Each line gets a separate Bash, so even "exit 0" cannot skip later checks.
        Some(
            lines
                .into_iter()
                .map(|line| {
                    let quoted = crate::workspace::shell_quote(line);
                    format!("printf '\\n$ %s\\n' {quoted}\nbash -o pipefail -c {quoted} || exit $?\n")
                })
                .collect(),
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Job {
    Run,
    Checks,
    Setup,
}
impl Job {
    pub fn name(self) -> &'static str {
        match self {
            Self::Run => "Run",
            Self::Checks => "Checks",
            Self::Setup => "Setup",
        }
    }
}

pub fn shell(script: String) -> Shell {
    Shell::new("bash".into(), vec!["-c".into(), script])
}

pub(crate) fn git(root: &Path, args: &[&str]) -> anyhow::Result<String> {
    let out = Command::new("git")
        .current_dir(root)
        .env("GIT_LITERAL_PATHSPECS", "1")
        .env("ASKPASS_REASON", "Sign the selected changes for the commit requested in TJ.")
        .stdin(Stdio::null())
        .args(args)
        .output()?;
    ensure!(
        out.status.success(),
        "git {} failed. {} {}",
        args[0],
        String::from_utf8_lossy(&out.stderr).trim(),
        String::from_utf8_lossy(&out.stdout).trim()
    );
    String::from_utf8(out.stdout).context("Git returned a non-UTF-8 path")
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Head {
    pub branch: String,
    pub sha: String,
}
impl Head {
    pub fn read(root: &Path) -> anyhow::Result<Self> {
        let branch = git(root, &["symbolic-ref", "--short", "HEAD"])
            .context("Switch to a branch before committing or publishing")?
            .trim()
            .to_string();
        let sha = git(root, &["rev-parse", "--verify", "HEAD"]).unwrap_or_default().trim().to_string();
        Ok(Self { branch, sha })
    }
    pub fn verify(&self, root: &Path) -> anyhow::Result<()> {
        ensure!(*self == Self::read(root)?, "The branch or HEAD changed. Reopen the dialog to review it.");
        Ok(())
    }
    pub fn switch(&self, root: &Path, new: &str) -> anyhow::Result<()> {
        self.verify(root)?;
        if !new.is_empty() && new != self.branch {
            ensure!(!new.starts_with('-') && !new.starts_with('@'), "Choose a literal branch name.");
            git(root, &["check-ref-format", "--branch", new])?;
            git(root, &["switch", "-c", new])?;
        }
        Ok(())
    }
}

/// How far the checked-out branch has got, besides its uncommitted files.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Reach {
    pub head: Option<Head>,
    /// The remote's default branch ("origin/main"), when it's known.
    pub base: Option<String>,
    /// Commits the default branch doesn't have.
    pub ahead: usize,
    /// Commits the branch's pull request doesn't have.
    pub unpushed: usize,
}

impl Reach {
    /// Blocking. `pushed` is the commit the branch's pull request is at.
    pub fn read(root: &Path, pushed: Option<&str>) -> Self {
        let Ok(head) = Head::read(root) else { return Self::default() };
        let count = |from: &str| {
            git(root, &["rev-list", "--count", &format!("{from}..HEAD"), "--"])
                .ok()
                .and_then(|n| n.trim().parse().ok())
                .unwrap_or(0)
        };
        let base = crate::changes::default_base(root).ok().filter(|b| !b.is_empty() && !head.sha.is_empty());
        Self {
            ahead: base.as_deref().map_or(0, count),
            unpushed: pushed.filter(|sha| !sha.is_empty()).map_or(0, count),
            base: base.map(|b| crate::changes::branch_name(&b).to_owned()),
            head: Some(head),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub status: String,
    pub path: String,
    pub old: Option<String>,
    // Detect concurrent edits, including changes made by a formatter or another thread.
    stamp: Option<(u64, u64, i64, i64, u32)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub head: Head,
    pub entries: Vec<Entry>,
}

impl Snapshot {
    pub fn read(root: &Path) -> anyhow::Result<Self> {
        ensure!(
            git(root, &["rev-parse", "--show-prefix"])?.trim().is_empty(),
            "Open the repository root in TJ to commit files."
        );
        let head = Head::read(root)?;
        let status = git(
            root,
            &["--no-optional-locks", "status", "--porcelain=v1", "-z", "--untracked-files=all", "--renames"],
        )?;
        let mut fields = status.split_terminator('\0');
        let mut entries = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        while let Some(field) = fields.next() {
            let code = field.get(..2).context("Invalid Git status")?;
            ensure!(
                !matches!(code, "DD" | "AU" | "UD" | "UA" | "DU" | "AA" | "UU"),
                "Resolve merge conflicts before committing."
            );
            let path = field.get(3..).context("Missing Git path")?;
            ensure!(seen.insert(path), "Multiple changes share the path {path}. Resolve them separately in Git.");
            let from = if code.contains(['R', 'C']) {
                Some(fields.next().context("Missing rename source")?.to_owned())
            } else {
                None
            };
            let old = from.filter(|_| code.contains('R'));
            let stamp = match fs::symlink_metadata(root.join(path)) {
                Ok(m) => Some((m.ino(), m.size(), m.ctime(), m.ctime_nsec(), m.mode())),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
                Err(err) => return Err(err.into()),
            };
            entries.push(Entry { status: code.to_string(), path: path.into(), old, stamp });
        }
        Ok(Self { head, entries })
    }

    pub fn commit(&self, root: &Path, selection: &[usize], message: &str, branch: &str) -> anyhow::Result<String> {
        ensure!(!selection.is_empty(), "Select files first.");
        ensure!(!message.trim().is_empty(), "Enter a commit message.");
        ensure!(
            self == &Self::read(root)?,
            "Files changed, possibly during checks. Reload files and review the changes."
        );
        let mut paths = Vec::new();
        let mut new = Vec::new();
        for &index in selection {
            let entry = self.entries.get(index).context("Invalid selection")?;
            ensure!(!root.join(&entry.path).is_dir(), "Commit submodule or directory changes separately.");
            if let Some(old) = &entry.old {
                ensure!(
                    fs::symlink_metadata(root.join(old)).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound),
                    "The old path of a rename was reused. Commit this rename separately."
                );
                paths.push(old.as_str());
            }
            if entry.status == "??" {
                new.push(entry.path.as_str());
            }
            paths.push(entry.path.as_str());
        }
        self.head.switch(root, branch)?;
        // --only ignores unrelated staged files. Intent-to-add makes newly created
        // paths known to Git without staging their contents before hooks run.
        if !new.is_empty() {
            let mut args = vec!["add", "--intent-to-add", "--"];
            args.extend(new);
            git(root, &args)?;
        }
        let mut args = vec!["commit", "--only", "-m", message, "--"];
        args.extend(paths);
        git(root, &args)?;
        Ok(git(root, &["rev-parse", "--short", "HEAD"])?.trim().into())
    }
}

pub fn branch_name(subject: &str) -> String {
    let slug = subject
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|p| !p.is_empty())
        .take(8)
        .collect::<Vec<_>>()
        .join("-")
        .to_ascii_lowercase();
    if slug.is_empty() { "tj/changes".into() } else { format!("tj/{}", &slug[..slug.len().min(65)]) }
}

pub fn last_subject(root: &Path) -> anyhow::Result<String> {
    let message = git(root, &["log", "-1", "--format=%s"])?;
    if message.trim().is_empty() {
        bail!("Commit changes before creating a PR.");
    }
    Ok(message.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["config", "user.name", "Test"],
            &["config", "user.email", "test@example.com"],
            &["config", "commit.gpgSign", "false"],
            &["config", "core.hooksPath", "/dev/null"],
        ] {
            git(root, args).unwrap();
        }
        dir
    }

    #[test]
    fn commit_only_selected_files_preserves_the_other_index_entries() {
        let d = repo();
        let root = d.path();
        for f in ["keep", "gone", "old", "edited", "foo1"] {
            fs::write(root.join(f), "base").unwrap();
        }
        git(root, &["add", "."]).unwrap();
        git(root, &["commit", "-m", "base"]).unwrap();
        git(root, &["mv", "old", "renamed file"]).unwrap();
        fs::remove_file(root.join("gone")).unwrap();
        fs::write(root.join("keep"), "staged").unwrap();
        git(root, &["add", "keep"]).unwrap();
        fs::write(root.join("keep"), "unstaged").unwrap();
        for f in ["foo1", "foo*", "edited", "-new file"] {
            fs::write(root.join(f), "update").unwrap();
        }
        let s = Snapshot::read(root).unwrap();
        let selection: Vec<_> = s
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| !matches!(e.path.as_str(), "keep" | "foo1"))
            .map(|(i, _)| i)
            .collect();
        let message = "Include edits\n\nCo-authored-by: Test <test@example.com>";
        s.commit(root, &selection, message, "feature").unwrap();
        assert_eq!(Head::read(root).unwrap().branch, "feature");
        assert_eq!(git(root, &["show", ":keep"]).unwrap(), "staged");
        assert_eq!(fs::read_to_string(root.join("keep")).unwrap(), "unstaged");
        assert_eq!(git(root, &["show", "HEAD:foo1"]).unwrap(), "base");
        assert_eq!(git(root, &["show", "HEAD:foo*"]).unwrap(), "update");
        assert_eq!(git(root, &["show", "HEAD:-new file"]).unwrap(), "update");
        assert_eq!(git(root, &["show", "HEAD:edited"]).unwrap(), "update");
        assert_eq!(git(root, &["show", "HEAD:renamed file"]).unwrap(), "base");
        assert!(git(root, &["show", "HEAD:old"]).is_err());
        assert!(git(root, &["show", "HEAD:gone"]).is_err());
        assert_eq!(git(root, &["log", "-1", "--format=%B"]).unwrap().trim(), message);
    }

    #[test]
    fn stale_commit_does_not_create_a_branch_or_change_the_index() {
        let d = repo();
        let root = d.path();
        fs::write(root.join("new"), "old").unwrap();
        let s = Snapshot::read(root).unwrap();
        fs::write(root.join("new"), "edited").unwrap();
        assert!(s.commit(root, &[0], "title", "branch").is_err());
        assert_eq!(Head::read(root).unwrap().branch, "main");
        assert!(git(root, &["ls-files"]).unwrap().is_empty());
        let fresh = Snapshot::read(root).unwrap();
        assert!(fresh.commit(root, &[0], "title", "-bad").is_err());
        fresh.commit(root, &[0], "Initial", "").unwrap();
        assert_eq!(last_subject(root).unwrap(), "Initial");
        assert!(fresh.head.verify(root).is_err());
    }

    #[test]
    fn checks_stop_on_a_failed_pipeline_and_keep_quoted_arguments() {
        let d = tempfile::tempdir().unwrap();
        let commands = Commands {
            checks: "# comment\nexit 0\nprintf '%s' \"it's here\" > result\nfalse | true\ntouch unexpected".into(),
            ..Default::default()
        };
        let script = commands.script(Job::Checks).unwrap();
        let out = Command::new("bash").current_dir(d.path()).args(["-c", &script]).output().unwrap();
        assert!(!out.status.success());
        assert_eq!(fs::read_to_string(d.path().join("result")).unwrap(), "it's here");
        assert!(!d.path().join("unexpected").exists());
        assert!(commands.script(Job::Run).is_none());
        assert_eq!(branch_name("Fix agents’ UI!"), "tj/fix-agents-ui");
    }
}
