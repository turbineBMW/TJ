//! Making and removing a repository's linked worktrees, with plain Git or with the project's own
//! scripts.
//!
//! A project's script can put the checkout anywhere and print anything: TJ finds the new one by
//! comparing `git worktree list` from before and after, and never reads the script's output for it.
//! Everything here blocks, so call it on the background executor.

use std::{
    fs::File,
    os::unix::process::CommandExt as _,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::{Context as _, bail, ensure};

use crate::workspace::shell_quote;

/// How much of a script's output is kept to show.
const TAIL_BYTES: u64 = 4096;
const POLL: Duration = Duration::from_millis(50);

/// One checkout of a repository, as `git worktree list` has it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tree {
    pub path: PathBuf,
    /// `None` when HEAD is detached.
    pub branch: Option<String>,
}

fn git(root: &Path, args: &[&str]) -> anyhow::Result<String> {
    let out = Command::new("git").current_dir(root).stdin(Stdio::null()).args(args).output()?;
    ensure!(out.status.success(), "git {} failed. {}", args[0], String::from_utf8_lossy(&out.stderr).trim());
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Every checkout of `root`'s repository, the main one first.
pub fn list(root: &Path) -> anyhow::Result<Vec<Tree>> {
    let out = git(root, &["worktree", "list", "--porcelain", "-z"])?;
    Ok(parse_list(&out))
}

fn parse_list(out: &str) -> Vec<Tree> {
    let mut trees: Vec<Tree> = Vec::new();
    for field in out.split('\0') {
        if let Some(path) = field.strip_prefix("worktree ") {
            trees.push(Tree { path: path.into(), branch: None });
        } else if let (Some(branch), Some(tree)) = (field.strip_prefix("branch refs/heads/"), trees.last_mut()) {
            tree.branch = Some(branch.to_string());
        }
    }
    trees
}

/// Only names that are safe in any command, however its placeholders are quoted.
pub fn check_branch(name: &str) -> anyhow::Result<()> {
    ensure!(!name.is_empty(), "Enter a branch name.");
    ensure!(
        name.chars().all(|c| c.is_alphanumeric() || "/._-+".contains(c)),
        "Use letters, digits, / . _ - and + in the branch name."
    );
    let valid = Command::new("git").args(["check-ref-format", "--branch", name]).output()?;
    ensure!(!name.starts_with('-') && valid.status.success(), "Git doesn't allow the branch name {name}.");
    Ok(())
}

/// Where a new branch starts: the remote's default branch, else what's checked out.
pub fn default_base(root: &Path) -> String {
    git(root, &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"])
        .ok()
        .map(|name| name.trim().to_string())
        .or_else(|| {
            ["origin/main", "origin/master"]
                .into_iter()
                .map(String::from)
                .find(|name| git(root, &["rev-parse", "--verify", "--quiet", &format!("refs/remotes/{name}")]).is_ok())
        })
        .unwrap_or_else(|| "HEAD".into())
}

/// The folder TJ uses without a script: `.wt/<repository>-<branch>` beside the main checkout.
pub fn default_path(main: &Path, branch: &str) -> PathBuf {
    let repo = main.file_name().unwrap_or_default().to_string_lossy();
    main.parent().unwrap_or(main).join(".wt").join(format!("{repo}-{}", folder_name(branch)))
}

fn folder_name(branch: &str) -> String {
    branch.replace('/', "-")
}

/// Create and remove commands for scripts with a usual name in a usual place, for the user to
/// see and confirm. Nothing is run to find them.
pub fn suggested(main: &Path) -> (String, String) {
    let find = |names: &[&str]| {
        ["developer_scripts", "scripts", "script", "bin", "tools", ""].iter().find_map(|dir| {
            names.iter().find_map(|name| {
                let relative = Path::new(dir).join(format!("{name}.sh"));
                main.join(&relative).is_file().then_some(relative)
            })
        })
    };
    let command =
        |script: PathBuf, flags: &str| format!("bash {}{flags} {{branch}}", quote_if_needed(&script.to_string_lossy()));
    let create = find(&["create-worktree", "new-worktree", "add-worktree", "worktree-create", "worktree-add"])
        .map(|script| command(script, ""));
    let remove = find(&["destroy-worktree", "remove-worktree", "delete-worktree", "worktree-remove"]).map(|script| {
        // TJ asked already, and the script has no terminal to ask in.
        let asks = std::fs::read_to_string(main.join(&script)).is_ok_and(|text| text.contains("--yes)"));
        command(script, if asks { " --yes" } else { "" })
    });
    (create.unwrap_or_default(), remove.unwrap_or_default())
}

fn quote_if_needed(text: &str) -> String {
    if text.chars().all(|c| c.is_alphanumeric() || "/._-+".contains(c)) { text.into() } else { shell_quote(text) }
}

/// A command has to say which worktree it's about.
pub fn check_command(command: &str) -> anyhow::Result<()> {
    ensure!(
        command.trim().is_empty()
            || ["{branch}", "{name}", "{path}", "TJ_WORKTREE_"].iter().any(|used| command.contains(used)),
        "Worktree commands need {{branch}}, {{name}} (the branch with - for /) or {{path}}."
    );
    Ok(())
}

/// What a command's placeholders stand for.
struct Values<'a> {
    branch: &'a str,
    path: &'a Path,
    base: &'a str,
}

impl Values<'_> {
    fn fill(&self, command: &str) -> String {
        command
            .replace("{branch}", &quote_if_needed(self.branch))
            .replace("{name}", &quote_if_needed(&folder_name(self.branch)))
            .replace("{base}", &quote_if_needed(self.base))
            .replace("{path}", &quote_if_needed(&self.path.to_string_lossy()))
    }
}

/// A command under way: what it printed last, and a way to stop it.
#[derive(Clone, Default)]
pub struct Progress {
    tail: Arc<Mutex<String>>,
    stop: Arc<AtomicBool>,
}

impl Progress {
    pub fn tail(&self) -> String {
        self.tail.lock().unwrap().clone()
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    /// Run a Bash command in `dir`, without a terminal, so scripts take their non-interactive path.
    /// Its output goes to a file rather than a pipe: a server the script leaves running keeps
    /// the output open, and TJ mustn't wait for it.
    fn run(&self, dir: &Path, script: &str, values: &Values) -> anyhow::Result<()> {
        let mut output = tempfile::tempfile()?;
        let mut child = Command::new("bash")
            .args(["-o", "pipefail", "-c", script])
            .current_dir(dir)
            .env("TJ_WORKTREE_BRANCH", values.branch)
            .env("TJ_WORKTREE_PATH", values.path)
            .env("TJ_WORKTREE_BASE", values.base)
            .env("ASKPASS_REASON", format!("Worktree command for {} asked for in TJ.", values.branch))
            .stdin(Stdio::null())
            .stdout(output.try_clone()?)
            .stderr(output.try_clone()?)
            .process_group(0)
            .spawn()
            .context("could not start bash")?;
        let status = loop {
            let ended = child.try_wait()?;
            self.read_tail(&mut output);
            if let Some(status) = ended {
                break status;
            }
            if self.stop.load(Ordering::Relaxed) {
                let group = format!("-{}", child.id());
                let _ = Command::new("kill").args(["-TERM", "--", &group]).status();
                // Time to clean up after itself, then it's made to.
                for _ in 0..40 {
                    if child.try_wait()?.is_some() {
                        bail!("Stopped.");
                    }
                    std::thread::sleep(POLL);
                }
                let _ = Command::new("kill").args(["-KILL", "--", &group]).status();
                child.wait()?;
                bail!("Stopped.");
            }
            std::thread::sleep(POLL);
        };
        ensure!(status.success(), "The command failed ({status}).");
        Ok(())
    }

    fn read_tail(&self, output: &mut File) {
        // The child writes at its own end of the same file, so read through a separate position.
        use std::os::unix::fs::FileExt as _;
        let Ok(length) = output.metadata().map(|m| m.len()) else { return };
        let start = length.saturating_sub(TAIL_BYTES);
        let mut bytes = vec![0; (length - start) as usize];
        if output.read_exact_at(&mut bytes, start).is_ok() {
            *self.tail.lock().unwrap() = plain_text(&String::from_utf8_lossy(&bytes));
        }
    }
}

/// Without terminal colours and cursor moves.
fn plain_text(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => {
                if chars.next_if_eq(&'[').is_some() {
                    while chars.next().is_some_and(|c| !('@'..='~').contains(&c)) {}
                }
            }
            '\r' => {}
            c => plain.push(c),
        }
    }
    plain
}

/// What to make.
#[derive(Clone, Debug)]
pub struct Request {
    pub main: PathBuf,
    pub branch: String,
    /// What a new branch starts from; a project's command may ignore it.
    pub base: String,
    /// The project's own command; plain Git when empty.
    pub command: String,
}

/// What came of a [`Request`]. A script can fail after the checkout is there (starting its
/// services, say), so there can be both a tree and an error.
#[derive(Debug)]
pub struct Made {
    pub tree: Option<Tree>,
    pub error: Option<String>,
    /// The branch was checked out already; nothing was run.
    pub existed: bool,
}

pub fn create(request: &Request, progress: &Progress) -> anyhow::Result<Made> {
    let Request { main, branch, base, command } = request;
    check_branch(branch)?;
    check_command(command)?;
    let before = list(main)?;
    if let Some(tree) = before.iter().find(|t| t.branch.as_ref() == Some(branch) && t.path.is_dir()) {
        return Ok(Made { tree: Some(tree.clone()), error: None, existed: true });
    }
    let path = default_path(main, branch);
    let result = if command.trim().is_empty() {
        add_with_git(main, branch, base, &path)
    } else {
        let values = Values { branch, path: &path, base };
        progress.run(main, &values.fill(command), &values)
    };
    let new: Vec<Tree> =
        list(main)?.into_iter().filter(|t| t.path.is_dir() && !before.iter().any(|b| b.path == t.path)).collect();
    // A script may name the branch its own way; then the one new checkout is the one it made.
    let tree = match new.iter().find(|t| t.branch.as_ref() == Some(branch)) {
        Some(tree) => Some(tree.clone()),
        None if new.len() == 1 => new.into_iter().next(),
        None => None,
    };
    let error = match (result, &tree) {
        (Err(err), _) => Some(format!("{err:#}")),
        (Ok(()), None) => Some("The command finished, but Git lists no new worktree.".into()),
        (Ok(()), Some(_)) => None,
    };
    Ok(Made { tree, error, existed: false })
}

fn add_with_git(main: &Path, branch: &str, base: &str, path: &Path) -> anyhow::Result<()> {
    ensure!(!path.exists(), "{} already exists.", path.display());
    let path = path.to_str().context("The folder's name isn't UTF-8.")?;
    if git(main, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")]).is_ok() {
        git(main, &["worktree", "add", path, branch])?;
    } else if git(main, &["rev-parse", "--verify", "--quiet", &format!("refs/remotes/origin/{branch}")]).is_ok() {
        git(main, &["worktree", "add", "--track", "-b", branch, path, &format!("origin/{branch}")])?;
    } else {
        ensure!(!base.starts_with('-'), "Choose a branch or commit to start from.");
        let base = if base.trim().is_empty() { "HEAD" } else { base.trim() };
        git(main, &["worktree", "add", "--no-track", "-b", branch, path, base])?;
    }
    Ok(())
}

/// What removing a worktree would lose or leave.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Condition {
    pub main: PathBuf,
    pub tree: Tree,
    /// Uncommitted files, new ones included.
    pub uncommitted: usize,
    /// Files and folders Git ignores (`.env`, build output). Git removes them without a word.
    pub ignored: Vec<String>,
    /// Commits on no remote and no other branch.
    pub unpushed: usize,
}

pub fn condition(path: &Path) -> anyhow::Result<Condition> {
    let trees = list(path)?;
    let main = trees.first().context("Git lists no checkouts.")?.path.clone();
    let tree = trees.into_iter().skip(1).find(|t| t.path == path).context("This is the main checkout.")?;
    let uncommitted = git(path, &["status", "--porcelain", "--untracked-files=all"])?.lines().count();
    let ignored = git(path, &["ls-files", "--others", "--ignored", "--exclude-standard", "--directory", "-z"])?;
    let ignored = ignored.split('\0').filter(|p| !p.is_empty()).map(str::to_owned).collect();
    let mut commits = vec!["rev-list".to_string(), "--count".into(), "HEAD".into(), "--not".into(), "--remotes".into()];
    if let Some(branch) = &tree.branch {
        commits.push(format!("--exclude={branch}"));
    }
    commits.push("--branches".into());
    let commits: Vec<&str> = commits.iter().map(String::as_str).collect();
    let unpushed = git(path, &commits)?.trim().parse().unwrap_or(0);
    Ok(Condition { main, tree, uncommitted, ignored, unpushed })
}

/// Remove the worktree `seen` describes, if it's still as described: a script may throw changes
/// away without asking. Plain Git also deletes the branch once it's merged. Returns what to
/// tell the user.
pub fn remove(seen: &Condition, command: &str, discard: bool, progress: &Progress) -> anyhow::Result<String> {
    check_command(command)?;
    let now = condition(&seen.tree.path)?;
    ensure!(now == *seen, "The worktree changed since you opened this. Check it again.");
    ensure!(discard || now.uncommitted == 0, "It has uncommitted changes.");
    let path = &now.tree.path;
    let gone = || Ok::<_, anyhow::Error>(!list(&now.main)?.iter().any(|t| t.path == *path));
    if command.trim().is_empty() {
        let shown = path.to_str().context("The folder's name isn't UTF-8.")?;
        let mut args = vec!["worktree", "remove"];
        if discard && now.uncommitted > 0 {
            args.push("--force");
        }
        args.push(shown);
        git(&now.main, &args)?;
        let deleted = now.tree.branch.as_ref().is_some_and(|b| git(&now.main, &["branch", "-d", b]).is_ok());
        return Ok(match &now.tree.branch {
            Some(branch) if deleted => format!("Removed the worktree and its merged branch {branch}."),
            Some(branch) => format!("Removed the worktree. Branch {branch} is kept."),
            None => "Removed the worktree.".into(),
        });
    }
    let branch = now.tree.branch.as_deref().unwrap_or_default();
    ensure!(
        !branch.is_empty() || !(command.contains("{branch}") || command.contains("{name}")),
        "This worktree isn't on a branch, which the remove command needs."
    );
    let values = Values { branch, path, base: "" };
    let result = progress.run(&now.main, &values.fill(command), &values);
    match (result, gone()?) {
        (Ok(()), true) => Ok("Removed the worktree.".into()),
        (Err(err), true) => Ok(format!("Removed the worktree, but its command reported a problem. {err:#}")),
        (Ok(()), false) => bail!("The command finished, but the worktree is still there."),
        (Err(err), false) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub fn repo() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().canonicalize().unwrap().join("My Repo");
        std::fs::create_dir(&main).unwrap();
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["config", "user.name", "Test"],
            &["config", "user.email", "test@example.com"],
            &["config", "commit.gpgsign", "false"],
            &["commit", "-q", "--allow-empty", "-m", "initial"],
        ] {
            git(&main, args).unwrap();
        }
        (dir, main)
    }

    fn request(main: &Path, branch: &str, command: &str) -> Request {
        Request { main: main.into(), branch: branch.into(), base: "HEAD".into(), command: command.into() }
    }

    #[test]
    fn git_makes_a_worktree_and_removes_it_with_its_merged_branch() {
        let (_dir, main) = repo();
        let made = create(&request(&main, "fix/one", ""), &Progress::default()).unwrap();
        let tree = made.tree.unwrap();
        assert_eq!((made.error, made.existed), (None, false));
        assert_eq!(tree.path, main.with_file_name(".wt").join("My Repo-fix-one"));
        assert_eq!(tree.branch.as_deref(), Some("fix/one"));
        assert!(create(&request(&main, "fix/one", ""), &Progress::default()).unwrap().existed);

        let seen = condition(&tree.path).unwrap();
        assert_eq!((seen.uncommitted, seen.unpushed), (0, 0));
        assert!(seen.ignored.is_empty());
        let exclude = main.join(".git/info/exclude");
        std::fs::create_dir_all(exclude.parent().unwrap()).unwrap();
        std::fs::write(exclude, ".env\nbuild\n").unwrap();
        std::fs::create_dir(tree.path.join("build")).unwrap();
        std::fs::write(tree.path.join("build/x"), "").unwrap();
        std::fs::write(tree.path.join(".env"), "KEY=1").unwrap();
        assert!(remove(&seen, "", false, &Progress::default()).is_err(), "the user hasn't seen those yet");
        let seen = condition(&tree.path).unwrap();
        assert_eq!((seen.uncommitted, seen.ignored.as_slice()), (0, &[".env".to_string(), "build/".into()][..]));
        assert!(remove(&seen, "", false, &Progress::default()).unwrap().contains("merged branch fix/one"));
        assert!(!tree.path.exists());
        assert!(condition(&main).is_err(), "the main checkout is never offered");
    }

    #[test]
    fn a_script_may_choose_the_folder_and_branch_and_leave_a_server_running() {
        let (_dir, main) = repo();
        let script = "echo starting; git worktree add -q \"../odd place\" -b task/{name}; sleep 30 & echo \"$TJ_WORKTREE_BRANCH\"";
        let progress = Progress::default();
        let started = std::time::Instant::now();
        let made = create(&request(&main, "fix/two", script), &progress).unwrap();
        assert!(started.elapsed() < Duration::from_secs(10), "waited for the server");
        assert_eq!(made.error, None);
        let tree = made.tree.unwrap();
        assert_eq!(tree.path, main.with_file_name("odd place"));
        assert_eq!(tree.branch.as_deref(), Some("task/fix-two"));
        assert!(progress.tail().contains("starting") && progress.tail().contains("fix/two"));
    }

    #[test]
    fn a_script_that_fails_after_making_the_checkout_reports_both() {
        let (_dir, main) = repo();
        let made =
            create(&request(&main, "three", "git worktree add -q {path} -b {branch}; exit 4"), &Progress::default())
                .unwrap();
        assert!(made.tree.is_some());
        assert!(made.error.unwrap().contains('4'));
        let made = create(&request(&main, "four", "true {branch}"), &Progress::default()).unwrap();
        assert!(made.tree.is_none() && made.error.unwrap().contains("no new worktree"));
    }

    #[test]
    fn a_running_script_can_be_stopped() {
        let (_dir, main) = repo();
        let progress = Progress::default();
        let stopper = progress.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            stopper.stop();
        });
        let started = std::time::Instant::now();
        let made = create(&request(&main, "five", "sleep 30; true {branch}"), &progress).unwrap();
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(made.error.as_deref(), Some("Stopped."));
    }

    #[test]
    fn uncommitted_changes_are_only_thrown_away_when_asked() {
        let (_dir, main) = repo();
        let path = create(&request(&main, "six", ""), &Progress::default()).unwrap().tree.unwrap().path;
        let clean = condition(&path).unwrap();
        std::fs::write(path.join("work"), "unsaved").unwrap();
        let script = "git worktree remove --force {path}";
        // A script that forces mustn't run on changes the user hasn't seen, or hasn't let go.
        assert!(remove(&clean, script, true, &Progress::default()).unwrap_err().to_string().contains("changed"));
        let seen = condition(&path).unwrap();
        assert_eq!(seen.uncommitted, 1);
        assert!(remove(&seen, script, false, &Progress::default()).is_err());
        assert!(remove(&seen, "", false, &Progress::default()).is_err());
        assert!(path.join("work").exists());
        remove(&seen, script, true, &Progress::default()).unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn unpushed_commits_are_counted_and_their_branch_is_kept() {
        let (_dir, main) = repo();
        let path = create(&request(&main, "seven", ""), &Progress::default()).unwrap().tree.unwrap().path;
        git(&path, &["commit", "-q", "--allow-empty", "-m", "work"]).unwrap();
        let seen = condition(&path).unwrap();
        assert_eq!(seen.unpushed, 1);
        assert!(remove(&seen, "", false, &Progress::default()).unwrap().contains("seven is kept"));
        assert!(git(&main, &["rev-parse", "--verify", "refs/heads/seven"]).is_ok());
    }

    #[test]
    fn finds_scripts_by_name_and_checks_commands_and_branches() {
        let (_dir, main) = repo();
        assert_eq!(suggested(&main), (String::new(), String::new()));
        std::fs::create_dir(main.join("developer_scripts")).unwrap();
        std::fs::write(main.join("developer_scripts/create-worktree.sh"), "").unwrap();
        std::fs::write(main.join("developer_scripts/destroy-worktree.sh"), "case x in --yes) ;; esac").unwrap();
        assert_eq!(
            suggested(&main),
            (
                "bash developer_scripts/create-worktree.sh {branch}".into(),
                "bash developer_scripts/destroy-worktree.sh --yes {branch}".into()
            )
        );
        assert!(check_command("").is_ok() && check_command("make {name}").is_ok());
        assert!(check_command("make worktree").is_err());
        for bad in ["", "-x", "a b", "a;b", "$(x)", "a..b", "x.lock"] {
            assert!(check_branch(bad).is_err(), "{bad}");
        }
        assert!(check_branch("feat/new-thing_2").is_ok());
    }

    #[test]
    fn colours_are_left_out_of_the_output() {
        assert_eq!(plain_text("\u{1b}[32mok\u{1b}[0m\r\nnext"), "ok\nnext");
    }

    /// Runs a real repository's own scripts: `TJ_WORKTREE_REPO=<a throwaway clone> cargo test --
    /// --ignored live_worktree`.
    #[test]
    #[ignore]
    fn live_worktree_scripts() {
        let main = PathBuf::from(std::env::var("TJ_WORKTREE_REPO").unwrap()).canonicalize().unwrap();
        let (create_command, remove_command) = suggested(&main);
        println!("create: {create_command}\nremove: {remove_command}");
        let progress = Progress::default();
        let made = create(&request(&main, "fix/tj-live-test", &create_command), &progress).unwrap();
        println!("{made:?}\n{}", progress.tail());
        assert_eq!(made.error, None);
        let seen = condition(&made.tree.unwrap().path).unwrap();
        println!("{seen:?}");
        let progress = Progress::default();
        println!("{}\n{}", remove(&seen, &remove_command, false, &progress).unwrap(), progress.tail());
        assert!(!seen.tree.path.exists());
    }
}
