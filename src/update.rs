//! Self-update checks against GitHub's `main` branch and the modal terminal that pulls `main`
//! and runs `./install.sh`.
//!
//! `build.rs` records the commit SHA the running binary was built from (`TJ_GIT_SHA`), and Cargo
//! records the source checkout (`CARGO_MANIFEST_DIR`). Periodic background checks compare GitHub's
//! `main` against that commit without ever prompting for SSH passphrases or credentials; local
//! unpushed commits ahead of `origin/main` are recognized as already up to date.

use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

use alacritty_terminal::tty::Shell;
use anyhow::{Context as _, bail};
use gpui_kit::assets::IconName;
use gpui_kit::base::{h_flex, v_flex};
use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    dialog::Dialog,
};
use gpui_kit::{TestSupportExt as _, *};
use serde_json::Value;

use crate::github::{self, Remote};
use crate::terminal::{self, TerminalExited, TerminalView};
use crate::working::ActivityDot;
use crate::workspace::Workspace;

/// Delay after startup before the first background update check.
pub const FIRST_CHECK: Duration = Duration::from_secs(5);
/// How often TJ checks GitHub for new commits on `main`.
pub const CHECK_EVERY: Duration = Duration::from_secs(30 * 60);
/// In power-saver mode, check half as often.
pub const CHECK_EVERY_POWER_SAVER: Duration = Duration::from_secs(60 * 60);

pub fn check_interval(power_saver: bool) -> Duration {
    if power_saver { CHECK_EVERY_POWER_SAVER } else { CHECK_EVERY }
}

const BRANCH: &str = "main";
const DEFAULT_REMOTE: &str = "origin";

const UPDATE_SCRIPT: &str = r#"set -euo pipefail
cd "$1"
remote="$2"
echo "Updating TJ in $PWD"
branch=$(git symbolic-ref --short HEAD 2>/dev/null || true)
if [ "$branch" != "main" ]; then
  echo "+ git switch main"
  git switch main
fi
echo "+ git pull --ff-only $remote main"
git pull --ff-only "$remote" main
# This runs in a window of the host, which offers the restart itself.
echo "+ ./install.sh --no-restart"
./install.sh --no-restart
"#;

/// The full git commit SHA this binary was built from, if built inside a git checkout.
pub fn built_sha() -> Option<&'static str> {
    option_env!("TJ_GIT_SHA").filter(|s| !s.is_empty())
}

/// Short (7-character) commit SHA for display (e.g. in Settings -> About).
pub fn short_sha() -> Option<&'static str> {
    let sha = built_sha()?;
    Some(&sha[..sha.len().min(7)])
}

/// Where TJ's source checkout lives and which commit this binary was built from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub repo: PathBuf,
    pub built_sha: String,
}

impl Target {
    /// Detect the local TJ checkout this binary was built from. Returns `None` if the checkout
    /// directory no longer exists or lacks `.git` / `install.sh`.
    pub fn detect() -> Option<Self> {
        let built_sha = built_sha()?.to_string();
        let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        if repo.join(".git").exists() && repo.join("install.sh").is_file() {
            Some(Self { repo, built_sha })
        } else {
            None
        }
    }
}

/// An available update on GitHub's `main` branch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Update {
    /// The git remote to pull from (`origin`, or whichever remote points at GitHub).
    pub remote_name: String,
    /// The commit SHA at the tip of GitHub's `main`.
    pub remote_sha: String,
    /// How many commits ahead of the running binary `main` is, when known.
    pub ahead_by: Option<usize>,
    /// First line of the newest commit's message, when known.
    pub latest_subject: Option<String>,
}

impl Update {
    pub fn tooltip(&self) -> String {
        let detail = match (self.ahead_by, self.latest_subject.as_deref()) {
            (Some(1), Some(subject)) => format!("1 new commit on main: {}", truncate(subject, 56)),
            (Some(n), _) if n > 1 => format!("{n} new commits on main"),
            (Some(1), None) => "1 new commit on main".into(),
            (_, Some(subject)) => truncate(subject, 64),
            _ => "New commits on main".into(),
        };
        format!("Update TJ ({detail}) · Click to pull main and install")
    }
}

fn truncate(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        Some((cut, _)) => format!("{}…", text[..cut].trim_end()),
        None => text.to_string(),
    }
}

// ---------- checking GitHub ----------

/// Check whether `target`'s remote `main` branch has commits not included in `target.built_sha`.
/// Blocks on network and git subprocesses: run off the UI thread.
pub fn check(target: &Target) -> anyhow::Result<Option<Update>> {
    let gh_remote = github::remote(&target.repo).ok().flatten();
    let (remote_name, remote_sha, latest_subject, gh_token) = match &gh_remote {
        Some(remote) => fetch_github_main(&target.repo, remote)?,
        None => {
            let sha = ls_remote_main(&target.repo, DEFAULT_REMOTE)?;
            (DEFAULT_REMOTE.to_string(), sha, None, None)
        }
    };

    if remote_sha == target.built_sha || is_ancestor(&target.repo, &remote_sha, &target.built_sha) {
        return Ok(None);
    }

    let ahead_by = local_ahead_count(&target.repo, &target.built_sha, &remote_sha).or_else(|| {
        let (remote, token) = (gh_remote.as_ref()?, gh_token.as_deref()?);
        github_ahead_count(token, remote, &target.built_sha, &remote_sha)
    });

    Ok(Some(Update { remote_name, remote_sha, ahead_by, latest_subject }))
}

/// Fetch `main`'s tip SHA (and subject, when using the API) from GitHub without ever prompting
/// interactively: tries `gh`, then unauthenticated `curl`, then non-interactive `git ls-remote`.
fn fetch_github_main(repo: &Path, remote: &Remote) -> anyhow::Result<(String, String, Option<String>, Option<String>)> {
    if github::gh_installed()
        && let Ok(accounts) = github::accounts()
    {
        let guess = github::guess_account(&accounts, remote);
        let mut order: Vec<&String> = guess.iter().collect();
        order.extend(accounts.iter().filter(|a| Some(*a) != guess.as_ref()));
        for login in order {
            let Ok(token) = github::token(login) else { continue };
            if let Ok(value) = github::api_get(&token, &format!("repos/{}/commits/{BRANCH}", remote.slug()))
                && let Some((sha, subject)) = parse_commit_head(&value)
            {
                return Ok((remote.name.clone(), sha, subject, Some(token)));
            }
        }
    }

    if let Ok((sha, subject)) = curl_github_main(remote) {
        return Ok((remote.name.clone(), sha, subject, None));
    }

    let sha = ls_remote_main(repo, &remote.name)?;
    Ok((remote.name.clone(), sha, None, None))
}

fn curl_github_main(remote: &Remote) -> anyhow::Result<(String, Option<String>)> {
    let url = format!("https://api.github.com/repos/{}/commits/{BRANCH}", remote.slug());
    let mut cmd = Command::new("curl");
    cmd.args(["-fsSL", "--max-time", "10", "-H", "Accept: application/vnd.github+json", "-H", "User-Agent: tj", &url])
        .stdin(Stdio::null());
    crate::spawn_trace::record_cmd("update::curl_github_main", &cmd);
    let out = cmd.output().context("could not run curl")?;
    if !out.status.success() {
        bail!("curl failed");
    }
    let value: Value = serde_json::from_slice(&out.stdout)?;
    parse_commit_head(&value).context("unexpected GitHub commits response")
}

/// Non-interactive `git ls-remote <remote> refs/heads/main`. Disables terminal prompts and
/// `SSH_ASKPASS` so a background check can never pop up an auth dialog.
fn ls_remote_main(repo: &Path, remote: &str) -> anyhow::Result<String> {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(repo)
        .args(["-c", "core.sshCommand=ssh -o BatchMode=yes -o ConnectTimeout=10"])
        .args(["ls-remote", "--exit-code", remote, &format!("refs/heads/{BRANCH}")])
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("SSH_ASKPASS_REQUIRE", "never")
        .env_remove("SSH_ASKPASS")
        .stdin(Stdio::null());
    crate::spawn_trace::record_cmd("update::ls_remote_main", &cmd);
    let out = cmd.output().context("could not run git ls-remote")?;
    if !out.status.success() {
        bail!("git ls-remote failed");
    }
    parse_ls_remote(&String::from_utf8_lossy(&out.stdout)).context("no main ref in ls-remote output")
}

fn parse_ls_remote(output: &str) -> Option<String> {
    let sha = output.lines().next()?.split_whitespace().next()?;
    is_hex_sha(sha).then(|| sha.to_string())
}

fn parse_commit_head(value: &Value) -> Option<(String, Option<String>)> {
    let sha = value["sha"].as_str()?;
    if !is_hex_sha(sha) {
        return None;
    }
    let subject = value["commit"]["message"]
        .as_str()
        .and_then(|msg| msg.lines().next())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Some((sha.to_string(), subject))
}

fn is_hex_sha(s: &str) -> bool {
    s.len() >= 7 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Whether `ancestor` is already reachable from `descendant` in `repo`'s local git object store.
fn is_ancestor(repo: &Path, ancestor: &str, descendant: &str) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["merge-base", "--is-ancestor", ancestor, descendant])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn local_ahead_count(repo: &Path, base: &str, head: &str) -> Option<usize> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["rev-list", "--count", &format!("{base}..{head}")])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout).trim().parse::<usize>().ok().filter(|&n| n > 0)
}

fn github_ahead_count(token: &str, remote: &Remote, base: &str, head: &str) -> Option<usize> {
    let value = github::api_get(token, &format!("repos/{}/compare/{base}...{head}", remote.slug())).ok()?;
    parse_ahead_by(&value)
}

fn parse_ahead_by(value: &Value) -> Option<usize> {
    value["ahead_by"].as_u64().and_then(|n| usize::try_from(n).ok()).filter(|&n| n > 0)
}

// ---------- running the update in a modal terminal ----------

/// The login bash invocation that switches to `main`, fast-forward pulls from `remote`, and runs
/// `./install.sh`.
pub fn update_shell(repo: &Path, remote: &str) -> Shell {
    Shell::new(
        "bash".into(),
        vec![
            "-lc".into(),
            UPDATE_SCRIPT.into(),
            "tj-update".into(),
            repo.to_string_lossy().into_owned(),
            remote.to_string(),
        ],
    )
}

/// The binary to launch when restarting after an update: prefers `~/.local/bin/tj` (where
/// `install.sh` puts the new binary), falling back to the current executable path.
pub fn restart_binary(home: &Path) -> Option<PathBuf> {
    let installed = home.join(".local/bin/tj");
    if installed.is_file() {
        return Some(installed);
    }
    let exe = std::env::current_exe().ok()?;
    let raw = exe.to_string_lossy();
    let cleaned = PathBuf::from(raw.strip_suffix(" (deleted)").unwrap_or(&raw));
    cleaned.is_file().then_some(cleaned)
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum UpdateState {
    Running,
    Succeeded,
    Failed(Option<i32>),
    SpawnFailed(String),
}

/// The modal body: a live terminal running `git pull` + `./install.sh`, with a status strip and
/// Close / Retry / Restart actions underneath.
pub struct UpdateView {
    workspace: WeakEntity<Workspace>,
    repo: PathBuf,
    remote_name: String,
    remote_sha: String,
    shell_override: Option<Shell>,
    terminal: Option<Entity<TerminalView>>,
    state: UpdateState,
    _exit_sub: Option<Subscription>,
}

impl UpdateView {
    pub fn new(
        workspace: WeakEntity<Workspace>,
        repo: PathBuf,
        update: Update,
        shell_override: Option<Shell>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut this = Self {
            workspace,
            repo,
            remote_name: update.remote_name,
            remote_sha: update.remote_sha,
            shell_override,
            terminal: None,
            state: UpdateState::Running,
            _exit_sub: None,
        };
        this.start(window, cx);
        this
    }

    fn start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let shell = self.shell_override.clone().unwrap_or_else(|| update_shell(&self.repo, &self.remote_name));
        match TerminalView::spawn_command(Some(self.repo.clone()), shell, window, cx) {
            Ok(term) => {
                let sub = cx.subscribe(&term, |this, term, _: &TerminalExited, cx| {
                    let status = term.read(cx).exit_status();
                    if status.is_some_and(|s| s.success()) {
                        this.state = UpdateState::Succeeded;
                        let sha = this.remote_sha.clone();
                        let _ = this.workspace.update(cx, |w, cx| w.mark_update_installed(sha, cx));
                    } else {
                        this.state = UpdateState::Failed(status.and_then(|s| s.code()));
                    }
                    cx.notify();
                });
                term.read(cx).focus_handle(cx).focus(window, cx);
                self.terminal = Some(term);
                self.state = UpdateState::Running;
                self._exit_sub = Some(sub);
            }
            Err(err) => {
                self.terminal = None;
                self._exit_sub = None;
                self.state = UpdateState::SpawnFailed(format!("{err:#}"));
            }
        }
        cx.notify();
    }

    pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(term) = &self.terminal {
            term.read(cx).focus_handle(cx).focus(window, cx);
        }
    }

    fn restart(&self, cx: &mut Context<Self>) {
        let _ = self.workspace.update(cx, |w, cx| w.restart_after_update(cx));
    }
}

impl Render for UpdateView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (border, muted, success, danger) = (theme.border, theme.muted_foreground, theme.success, theme.danger);
        let term_bg = terminal::background(cx);

        let body = match (&self.terminal, &self.state) {
            (Some(term), _) => div()
                .flex_1()
                .min_h_0()
                .w_full()
                .rounded_md()
                .overflow_hidden()
                .border_1()
                .border_color(border)
                .bg(term_bg)
                .p_2()
                .child(term.clone())
                .into_any_element(),
            (None, UpdateState::SpawnFailed(msg)) => div()
                .flex_1()
                .min_h_0()
                .w_full()
                .rounded_md()
                .border_1()
                .border_color(border)
                .p_4()
                .text_sm()
                .text_color(danger)
                .child(format!("Could not start update terminal: {msg}"))
                .into_any_element(),
            (None, _) => div().flex_1().into_any_element(),
        };

        let status = match &self.state {
            UpdateState::Running => h_flex()
                .gap_2()
                .items_center()
                .text_sm()
                .text_color(muted)
                .child(ActivityDot::new().small())
                .child("Pulling main and running install.sh…"),
            UpdateState::Succeeded => h_flex()
                .gap_2()
                .items_center()
                .text_sm()
                .text_color(success)
                .child(Icon::new(IconName::CircleCheck).small())
                .child("Update installed. Restart TJ to use the new version."),
            UpdateState::Failed(code) => {
                let text = match code {
                    Some(code) => format!("Update failed (exit code {code})."),
                    None => "Update failed.".into(),
                };
                h_flex()
                    .gap_2()
                    .items_center()
                    .text_sm()
                    .text_color(danger)
                    .child(Icon::new(IconName::CircleAlert).small())
                    .child(text)
            }
            UpdateState::SpawnFailed(_) => h_flex()
                .gap_2()
                .items_center()
                .text_sm()
                .text_color(danger)
                .child(Icon::new(IconName::CircleAlert).small())
                .child("Could not start the update."),
        };

        let actions = match &self.state {
            UpdateState::Running => h_flex().gap_2().child(
                Button::new("update-close")
                    .small()
                    .outline()
                    .label("Close")
                    .on_click(|_, window, cx| window.close_dialog(cx)),
            ),
            UpdateState::Succeeded => h_flex()
                .gap_2()
                .child(
                    Button::new("update-close")
                        .small()
                        .ghost()
                        .label("Later")
                        .on_click(|_, window, cx| window.close_dialog(cx)),
                )
                .child(
                    Button::new("update-restart")
                        .small()
                        .primary()
                        .icon(IconName::RefreshCw)
                        .label("Restart TJ")
                        .on_click(cx.listener(|this, _, _, cx| this.restart(cx))),
                ),
            UpdateState::Failed(_) | UpdateState::SpawnFailed(_) => h_flex()
                .gap_2()
                .child(
                    Button::new("update-retry")
                        .small()
                        .outline()
                        .icon(IconName::RefreshCw)
                        .label("Retry")
                        .on_click(cx.listener(|this, _, window, cx| this.start(window, cx))),
                )
                .child(
                    Button::new("update-close")
                        .small()
                        .ghost()
                        .label("Close")
                        .on_click(|_, window, cx| window.close_dialog(cx)),
                ),
        };

        v_flex()
            .id("update-modal")
            .test_support()
            .size_full()
            .min_h_0()
            .gap_3()
            .child(body)
            .child(h_flex().gap_3().items_center().justify_between().child(status).child(actions))
    }
}

/// The dialog wrapping [`UpdateView`]: wide enough for build output, and kept open against
/// stray backdrop clicks so a release build isn't aborted by accident.
pub fn dialog(dialog: Dialog, view: &Entity<UpdateView>, window: &mut Window, _cx: &mut App) -> Dialog {
    let size = window.viewport_size();
    let title = h_flex()
        .gap_2()
        .items_center()
        .child(Icon::new(IconName::CircleArrowUp).small())
        .child(div().font_weight(FontWeight::SEMIBOLD).child("Update TJ"));
    dialog
        .w((size.width * 0.8).min(px(900.)))
        .h((size.height * 0.72).min(px(620.)))
        .overlay_closable(false)
        .title(title)
        .child(view.clone())
}

#[cfg(test)]
mod tests {
    use super::{Target, Update, check, parse_ahead_by, parse_commit_head};
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn temp_dir(name: &str) -> PathBuf {
        static N: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "tj-update-test-{}-{}-{name}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.com", "-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?} failed:\n{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// Create a bare `remote` repo and a local clone on `main` with one initial commit.
    fn repo_pair(name: &str) -> (PathBuf, PathBuf, PathBuf, String) {
        let root = temp_dir(name);
        let bare = root.join("remote.git");
        let work = root.join("local");
        std::fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "--bare", "-b", "main"]);
        git(&root, &["clone", bare.to_str().unwrap(), work.to_str().unwrap()]);
        std::fs::write(work.join("README.md"), "v1\n").unwrap();
        git(&work, &["add", "README.md"]);
        git(&work, &["commit", "-m", "initial"]);
        git(&work, &["push", "-u", "origin", "main"]);
        let sha = git(&work, &["rev-parse", "HEAD"]);
        (root, bare, work, sha)
    }

    fn push_remote_commit(root: &Path, bare: &Path, file: &str, contents: &str, msg: &str) -> String {
        let other = root.join(format!("other-{file}"));
        git(root, &["clone", bare.to_str().unwrap(), other.to_str().unwrap()]);
        std::fs::write(other.join(file), contents).unwrap();
        git(&other, &["add", file]);
        git(&other, &["commit", "-m", msg]);
        git(&other, &["push", "origin", "main"]);
        git(&other, &["rev-parse", "HEAD"])
    }

    #[test]
    fn up_to_date_returns_none() {
        let (root, _bare, work, sha) = repo_pair("up-to-date");
        let target = Target { repo: work, built_sha: sha };
        assert_eq!(check(&target).unwrap(), None);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn local_unpushed_commit_ahead_of_origin_is_not_an_update() {
        let (root, _bare, work, _initial) = repo_pair("ahead");
        std::fs::write(work.join("local.txt"), "wip\n").unwrap();
        git(&work, &["add", "local.txt"]);
        git(&work, &["commit", "-m", "local work"]);
        let local_sha = git(&work, &["rev-parse", "HEAD"]);
        let target = Target { repo: work, built_sha: local_sha };
        assert_eq!(check(&target).unwrap(), None);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn unfetched_remote_commit_is_reported_as_update() {
        let (root, bare, work, initial) = repo_pair("behind-unfetched");
        let remote_sha = push_remote_commit(&root, &bare, "next.txt", "v2\n", "new feature");
        let target = Target { repo: work, built_sha: initial };
        let update = check(&target).unwrap().expect("expected an update");
        assert_eq!(update.remote_sha, remote_sha);
        assert_eq!(update.remote_name, "origin");
        assert_eq!(update.ahead_by, None);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn fetched_remote_commits_count_ahead_by() {
        let (root, bare, work, initial) = repo_pair("behind-fetched");
        push_remote_commit(&root, &bare, "a.txt", "a\n", "first");
        let remote_sha = push_remote_commit(&root, &bare, "b.txt", "b\n", "second");
        git(&work, &["fetch", "origin"]);
        let target = Target { repo: work, built_sha: initial };
        let update = check(&target).unwrap().expect("expected an update");
        assert_eq!(update.remote_sha, remote_sha);
        assert_eq!(update.ahead_by, Some(2));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn diverged_branch_still_reports_remote_update() {
        let (root, bare, work, _initial) = repo_pair("diverged");
        std::fs::write(work.join("local.txt"), "local\n").unwrap();
        git(&work, &["add", "local.txt"]);
        git(&work, &["commit", "-m", "local"]);
        let local_sha = git(&work, &["rev-parse", "HEAD"]);
        let remote_sha = push_remote_commit(&root, &bare, "remote.txt", "remote\n", "remote");
        let target = Target { repo: work, built_sha: local_sha };
        let update = check(&target).unwrap().expect("expected an update");
        assert_eq!(update.remote_sha, remote_sha);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn parses_github_commit_and_compare_payloads() {
        let commit = serde_json::json!({
            "sha": "0123456789abcdef0123456789abcdef01234567",
            "commit": { "message": "Add update button\n\nLonger body." }
        });
        assert_eq!(
            parse_commit_head(&commit),
            Some(("0123456789abcdef0123456789abcdef01234567".into(), Some("Add update button".into())))
        );
        assert_eq!(parse_ahead_by(&serde_json::json!({ "ahead_by": 4 })), Some(4));
        assert_eq!(parse_ahead_by(&serde_json::json!({ "ahead_by": 0 })), None);
    }

    #[test]
    fn tooltip_formats_count_and_subject() {
        let one = Update {
            remote_name: "origin".into(),
            remote_sha: "abcdef1".into(),
            ahead_by: Some(1),
            latest_subject: Some("Fix layout".into()),
        };
        assert_eq!(one.tooltip(), "Update TJ (1 new commit on main: Fix layout) · Click to pull main and install");

        let many = Update {
            remote_name: "origin".into(),
            remote_sha: "abcdef1".into(),
            ahead_by: Some(5),
            latest_subject: Some("Fix layout".into()),
        };
        assert_eq!(many.tooltip(), "Update TJ (5 new commits on main) · Click to pull main and install");

        let subject_only = Update {
            remote_name: "origin".into(),
            remote_sha: "abcdef1".into(),
            ahead_by: None,
            latest_subject: Some("Polish header".into()),
        };
        assert_eq!(subject_only.tooltip(), "Update TJ (Polish header) · Click to pull main and install");
    }
}
