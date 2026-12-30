//! GitHub for a project, through the `gh` command on the right account.
//!
//! `gh` keeps one token per account in the keyring, but only one account is "active" at a
//! time. TJ never switches it: each call gets the token of the account the project uses
//! (`gh auth token --user <login>`) in `GH_TOKEN`, so two projects on two accounts work side by
//! side. Which account a project uses is picked from the remote (an owner or an SSH host alias
//! that names a login), else the first account that can push to the repository, and can be
//! changed per project.
//!
//! Local git work (fetch, pull, push, switching branches, checking out a pull request) runs
//! `git` in the project folder against the project's own remote URL, so an SSH host alias keeps
//! its key. For an HTTPS remote, git asks `gh` for credentials with the same token.
//!
//! Everything here blocks: run it off the UI thread.

use std::{
    io::Write as _,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use anyhow::{Context as _, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const HOST: &str = "github.com";

// ---------- running gh and git ----------

fn is_mise_shim_dir(dir: &Path) -> bool {
    dir.ends_with("mise/shims")
}

/// Resolve `gh` once, bypassing `mise/shims` so each call does not fork `mise` before `gh`.
fn resolve_gh_binary(dirs: Vec<PathBuf>, resolve_mise: impl FnOnce() -> Option<PathBuf>) -> PathBuf {
    let mut first_shim: Option<PathBuf> = None;
    let mut resolve_mise = Some(resolve_mise);
    for dir in &dirs {
        let candidate = dir.join("gh");
        if !candidate.is_file() {
            continue;
        }
        if !is_mise_shim_dir(dir) {
            return candidate;
        }
        if first_shim.is_none() {
            first_shim = Some(candidate);
            if let Some(real) = resolve_mise.take().and_then(|f| f())
                && real.is_absolute()
                && real.is_file()
                && !real.parent().is_some_and(is_mise_shim_dir)
            {
                return real;
            }
        }
    }
    first_shim.unwrap_or_else(|| PathBuf::from("gh"))
}

fn mise_which_gh() -> Option<PathBuf> {
    let mut cmd = Command::new("mise");
    cmd.args(["which", "gh"]).current_dir(crate::store::home_dir()).stdin(Stdio::null());
    crate::spawn_trace::record_cmd("github::mise_which_gh", &cmd);
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let path = PathBuf::from(std::str::from_utf8(&out.stdout).ok()?.trim());
    Some(path)
}

/// The `gh` binary, found once on `PATH` (or in `~/.local/bin`, where the installer puts it),
/// resolving through `mise which gh` once if `PATH` points at a mise shim.
fn gh_binary() -> PathBuf {
    static FOUND: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    FOUND
        .get_or_init(|| {
            let mut dirs: Vec<PathBuf> =
                std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
            dirs.push(crate::store::home_dir().join(".local/bin"));
            resolve_gh_binary(dirs, mise_which_gh)
        })
        .clone()
}

/// Whether `gh` is installed. Once confirmed, remembered so subsequent loads and update checks
/// don't fork `gh --version` again.
pub fn gh_installed() -> bool {
    static INSTALLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if INSTALLED.load(std::sync::atomic::Ordering::Relaxed) {
        return true;
    }
    let mut cmd = Command::new(gh_binary());
    cmd.arg("--version").stdout(Stdio::null()).stderr(Stdio::null());
    crate::spawn_trace::record_cmd("github::gh_installed", &cmd);
    let ok = cmd.status().is_ok();
    if ok {
        INSTALLED.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    ok
}

fn gh_command(token: Option<&str>) -> Command {
    let mut cmd = Command::new(gh_binary());
    cmd.env("GH_PROMPT_DISABLED", "1")
        .env("GH_NO_UPDATE_NOTIFIER", "1")
        .env("GH_SPINNER_DISABLED", "1")
        .env("NO_COLOR", "1")
        .env("GH_PAGER", "cat")
        .env_remove("GITHUB_TOKEN")
        .stdin(Stdio::null());
    match token {
        Some(token) => cmd.env("GH_TOKEN", token),
        None => cmd.env_remove("GH_TOKEN"),
    };
    cmd
}

/// The first useful line of a failed command's output.
fn failure(what: &str, out: &std::process::Output) -> anyhow::Error {
    let text = String::from_utf8_lossy(&out.stderr);
    let text = if text.trim().is_empty() { String::from_utf8_lossy(&out.stdout) } else { text };
    let message = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("hint:"))
        .take(3)
        .collect::<Vec<_>>()
        .join(" ");
    let message = message.strip_prefix("error: ").or_else(|| message.strip_prefix("fatal: ")).unwrap_or(&message);
    if message.is_empty() { anyhow::anyhow!("{what} failed") } else { anyhow::anyhow!("{message}") }
}

fn run_gh(token: Option<&str>, args: &[&str], input: Option<&str>) -> anyhow::Result<String> {
    let mut cmd = gh_command(token);
    cmd.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
    if input.is_some() {
        cmd.stdin(Stdio::piped());
    }
    crate::spawn_trace::record_cmd("github::run_gh", &cmd);
    let mut child = cmd.spawn().context("could not run gh (is the GitHub CLI installed?)")?;
    if let (Some(input), Some(mut stdin)) = (input, child.stdin.take()) {
        stdin.write_all(input.as_bytes())?;
    }
    let out = child.wait_with_output()?;
    if !out.status.success() {
        return Err(failure("gh", &out));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// `gh api` GET for other modules (e.g. checking for TJ updates).
pub(crate) fn api_get(token: &str, path: &str) -> anyhow::Result<Value> {
    api(token, "GET", path, None)
}

/// `gh api` with a JSON body; returns the parsed response (`null` for an empty one).
fn api(token: &str, method: &str, path: &str, body: Option<&Value>) -> anyhow::Result<Value> {
    let mut args = vec!["api", "-X", method, path, "-H", "Accept: application/vnd.github+json"];
    let input = body.map(Value::to_string);
    if input.is_some() {
        args.extend(["--input", "-"]);
    }
    let out = run_gh(Some(token), &args, input.as_deref())?;
    if out.trim().is_empty() { Ok(Value::Null) } else { Ok(serde_json::from_str(&out)?) }
}

fn git_command(root: &Path, token: Option<&str>) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(root).env("GIT_TERMINAL_PROMPT", "0").stdin(Stdio::null());
    if let Some(token) = token {
        // Only HTTPS remotes ask for credentials; SSH ones keep their host alias's key.
        let helper = format!("credential.helper=!'{}' auth git-credential", gh_binary().display());
        cmd.args(["-c", "credential.helper=", "-c", &helper]).env("GH_TOKEN", token);
    }
    cmd
}

fn git(root: &Path, token: Option<&str>, args: &[&str]) -> anyhow::Result<String> {
    let mut cmd = git_command(root, token);
    cmd.args(args);
    crate::spawn_trace::record_cmd("github::git", &cmd);
    let out = cmd.output().context("could not run git")?;
    if !out.status.success() {
        return Err(failure("git", &out));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

// ---------- accounts ----------

/// The GitHub accounts `gh` is logged in to, the active one first.
pub fn accounts() -> anyhow::Result<Vec<String>> {
    let out = run_gh(None, &["auth", "status", "--hostname", HOST, "--json", "hosts"], None)?;
    parse_accounts(&out)
}

pub fn parse_accounts(json: &str) -> anyhow::Result<Vec<String>> {
    let value: Value = serde_json::from_str(json)?;
    let mut entries: Vec<(bool, String)> = value["hosts"][HOST]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|a| a["state"].as_str().is_none_or(|s| s == "success"))
        .filter_map(|a| Some((a["active"].as_bool().unwrap_or(false), a["login"].as_str()?.to_string())))
        .collect();
    entries.sort_by_key(|(active, _)| !active);
    Ok(entries.into_iter().map(|(_, login)| login).collect())
}

/// The account's token, from gh's keyring. It never leaves this process except as `GH_TOKEN`
/// for the `gh` and `git` TJ runs.
pub fn token(login: &str) -> anyhow::Result<String> {
    let out = run_gh(None, &["auth", "token", "--hostname", HOST, "--user", login], None)?;
    let token = out.trim().to_string();
    if token.is_empty() {
        bail!("gh has no token for {login}; run `gh auth login`");
    }
    Ok(token)
}

/// The account most likely meant for a repository, from its remote alone: the one named like
/// the owner, else one named in the SSH host alias (`github_fieldhook` -> `fieldhook`).
pub fn guess_account(accounts: &[String], remote: &Remote) -> Option<String> {
    let owner = remote.owner.to_lowercase();
    let alias = remote.host.to_lowercase();
    accounts
        .iter()
        .find(|a| a.to_lowercase() == owner)
        .or_else(|| accounts.iter().find(|a| alias != HOST && alias.contains(&a.to_lowercase())))
        .cloned()
}

/// Pick the account for a repository: the guess from the remote if it can see the repository,
/// else the first that can push to it, else the first that can see it.
pub fn pick_account(accounts: &[String], remote: &Remote) -> anyhow::Result<(String, String, RepoInfo)> {
    let guess = guess_account(accounts, remote);
    let mut order: Vec<&String> = guess.iter().collect();
    order.extend(accounts.iter().filter(|a| Some(*a) != guess.as_ref()));
    let mut readable = None;
    let mut last_error = None;
    for login in order {
        let token = match token(login) {
            Ok(token) => token,
            Err(err) => {
                last_error = Some(err);
                continue;
            }
        };
        match repo_info(&token, remote) {
            Ok(info) if info.can_push || guess.as_ref() == Some(login) => return Ok((login.clone(), token, info)),
            Ok(info) => {
                readable.get_or_insert((login.clone(), token, info));
            }
            Err(err) => last_error = Some(err),
        }
    }
    readable.ok_or_else(|| last_error.unwrap_or_else(|| anyhow::anyhow!("no GitHub account can see {}", remote.slug())))
}

// ---------- the repository ----------

/// A project's GitHub remote.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Remote {
    /// The git remote's name (`origin`).
    pub name: String,
    /// The host part of the URL: `github.com`, or an SSH alias for it.
    pub host: String,
    pub owner: String,
    pub repo: String,
}

impl Remote {
    pub fn slug(&self) -> String {
        format!("{}/{}", self.owner, self.repo)
    }

    pub fn web_url(&self) -> String {
        format!("https://{HOST}/{}", self.slug())
    }
}

/// Read `host`, `owner` and `repo` from a remote URL: `git@host:owner/repo.git`,
/// `host:owner/repo`, `ssh://git@host[:port]/owner/repo.git` or `https://host/owner/repo`.
pub fn parse_remote_url(url: &str) -> Option<(String, String, String)> {
    let url = url.trim();
    let (host, path) = if let Some(rest) = url.split_once("://").map(|(_, rest)| rest) {
        let (authority, path) = rest.split_once('/')?;
        let host = authority.rsplit('@').next()?;
        let host = host.split(':').next()?;
        (host.to_string(), path.to_string())
    } else {
        // scp-like: [user@]host:path
        let (authority, path) = url.split_once(':')?;
        if authority.contains('/') {
            return None;
        }
        (authority.rsplit('@').next()?.to_string(), path.to_string())
    };
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let mut parts = path.split('/');
    let (owner, repo) = (parts.next()?, parts.next()?);
    if owner.is_empty() || repo.is_empty() || parts.next().is_some() || host.is_empty() {
        return None;
    }
    Some((host, owner.to_string(), repo.to_string()))
}

/// Whether a host from a remote URL is GitHub: github.com itself, or an SSH alias that ssh
/// resolves to it.
fn is_github_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case(HOST) || host.eq_ignore_ascii_case("ssh.github.com") {
        return true;
    }
    Command::new("ssh")
        .args(["-G", host])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| {
            String::from_utf8_lossy(&o.stdout).lines().any(|l| {
                l.strip_prefix("hostname ").is_some_and(|h| {
                    let h = h.trim();
                    h.eq_ignore_ascii_case(HOST) || h.eq_ignore_ascii_case("ssh.github.com")
                })
            })
        })
        .unwrap_or(false)
}

/// The project's GitHub remote: `origin` if it's on GitHub, else the first that is.
pub fn remote(root: &Path) -> anyhow::Result<Option<Remote>> {
    let out = git_command(root, None).args(["remote", "-v"]).output().context("could not run git")?;
    if !out.status.success() {
        return Ok(None);
    }
    let mut remotes: Vec<(String, String)> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| l.ends_with("(fetch)"))
        .filter_map(|l| {
            let mut parts = l.split_whitespace();
            Some((parts.next()?.to_string(), parts.next()?.to_string()))
        })
        .collect();
    remotes.sort_by_key(|(name, _)| name != "origin");
    for (name, url) in remotes {
        if let Some((host, owner, repo)) = parse_remote_url(&url)
            && is_github_host(&host)
        {
            return Ok(Some(Remote { name, host, owner, repo }));
        }
    }
    Ok(None)
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct RepoInfo {
    pub default_branch: String,
    pub description: Option<String>,
    pub private: bool,
    pub can_push: bool,
    pub allow_squash: bool,
    pub allow_merge: bool,
    pub allow_rebase: bool,
    pub delete_branch_on_merge: bool,
}

pub fn repo_info(token: &str, remote: &Remote) -> anyhow::Result<RepoInfo> {
    let v = api(token, "GET", &format!("repos/{}", remote.slug()), None)?;
    Ok(parse_repo_info(&v))
}

pub fn parse_repo_info(v: &Value) -> RepoInfo {
    let flag = |key: &str, default: bool| v[key].as_bool().unwrap_or(default);
    RepoInfo {
        default_branch: v["default_branch"].as_str().unwrap_or("main").to_string(),
        description: v["description"].as_str().filter(|d| !d.trim().is_empty()).map(str::to_owned),
        private: flag("private", false),
        can_push: v["permissions"]["push"].as_bool().unwrap_or(false),
        allow_squash: flag("allow_squash_merge", true),
        allow_merge: flag("allow_merge_commit", true),
        allow_rebase: flag("allow_rebase_merge", true),
        delete_branch_on_merge: flag("delete_branch_on_merge", false),
    }
}

// ---------- pull requests ----------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PrFilter {
    #[default]
    Open,
    Merged,
    Closed,
}

impl PrFilter {
    pub const ALL: [PrFilter; 3] = [PrFilter::Open, PrFilter::Merged, PrFilter::Closed];

    pub fn label(self) -> &'static str {
        match self {
            PrFilter::Open => "Open",
            PrFilter::Merged => "Merged",
            PrFilter::Closed => "Closed",
        }
    }

    fn state(self) -> &'static str {
        match self {
            PrFilter::Open => "open",
            PrFilter::Merged => "merged",
            PrFilter::Closed => "closed",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrState {
    Open,
    Draft,
    Merged,
    Closed,
}

impl PrState {
    pub fn label(self) -> &'static str {
        match self {
            PrState::Open => "Open",
            PrState::Draft => "Draft",
            PrState::Merged => "Merged",
            PrState::Closed => "Closed",
        }
    }
}

/// How a pull request's checks stand, rolled up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChecksState {
    None,
    Pending,
    Passing,
    Failing,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Check {
    pub name: String,
    pub state: ChecksState,
    /// What it says now: "Success", "In progress", "Failure".
    pub status: String,
    pub url: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PullRequest {
    pub number: u64,
    pub title: String,
    pub author: String,
    pub head: String,
    /// The commit its branch is at (empty when it wasn't asked for).
    pub head_sha: String,
    pub base: String,
    pub state: PrState,
    pub cross_repo: bool,
    /// `APPROVED`, `CHANGES_REQUESTED`, `REVIEW_REQUIRED`, or empty.
    pub review_decision: String,
    pub checks: Vec<Check>,
    pub additions: u64,
    pub deletions: u64,
    pub changed_files: u64,
    pub comments: usize,
    pub labels: Vec<String>,
    pub updated_at: String,
    pub url: String,
}

impl PullRequest {
    pub fn checks_state(&self) -> ChecksState {
        roll_up(&self.checks)
    }

    /// Some check hasn't finished, on a pull request that can still change. The roll-up can't
    /// say: a failed check wins it while others are still going.
    pub fn checks_running(&self) -> bool {
        matches!(self.state, PrState::Open | PrState::Draft)
            && self.checks.iter().any(|c| c.state == ChecksState::Pending)
    }
}

pub fn roll_up(checks: &[Check]) -> ChecksState {
    if checks.is_empty() {
        ChecksState::None
    } else if checks.iter().any(|c| c.state == ChecksState::Failing) {
        ChecksState::Failing
    } else if checks.iter().any(|c| c.state == ChecksState::Pending) {
        ChecksState::Pending
    } else {
        ChecksState::Passing
    }
}

const LIST_FIELDS: &str = "number,title,author,headRefName,headRefOid,baseRefName,isDraft,state,isCrossRepository,reviewDecision,statusCheckRollup,additions,deletions,changedFiles,comments,labels,updatedAt,url";

pub fn pull_requests(token: &str, remote: &Remote, filter: PrFilter) -> anyhow::Result<Vec<PullRequest>> {
    let slug = remote.slug();
    let out = run_gh(
        Some(token),
        &["pr", "list", "-R", &slug, "--state", filter.state(), "-L", "60", "--json", LIST_FIELDS],
        None,
    )?;
    let list: Vec<Value> = serde_json::from_str(&out)?;
    Ok(list.iter().map(parse_pull_request).collect())
}

/// One pull request of the repository, without its diff or comments.
pub fn pull_request_summary(token: &str, remote: &Remote, number: u64) -> anyhow::Result<PullRequest> {
    let (slug, n) = (remote.slug(), number.to_string());
    let out = run_gh(Some(token), &["pr", "view", &n, "-R", &slug, "--json", LIST_FIELDS], None)?;
    Ok(parse_pull_request(&serde_json::from_str(&out)?))
}

/// The open pull request for `branch` of the repository itself.
pub fn pull_request_of(token: &str, remote: &Remote, branch: &str) -> anyhow::Result<Option<u64>> {
    let slug = remote.slug();
    let args = ["pr", "list", "-R", &slug, "--head", branch, "--state", "open", "-L", "1", "--json", "number"];
    let found: Value = serde_json::from_str(&run_gh(Some(token), &args, None)?)?;
    Ok(found[0]["number"].as_u64())
}

/// The pull request `branch` of the repository itself is on: the open one, or the merged one it's
/// still exactly at (`sha`), so a branch that has moved on since starts over.
pub fn branch_pull_request(
    token: &str,
    remote: &Remote,
    branch: &str,
    sha: &str,
) -> anyhow::Result<Option<PullRequest>> {
    let slug = remote.slug();
    let args = ["pr", "list", "-R", &slug, "--head", branch, "--state", "all", "-L", "20", "--json", LIST_FIELDS];
    let list: Vec<Value> = serde_json::from_str(&run_gh(Some(token), &args, None)?)?;
    Ok(pick_branch_pull_request(list.iter().map(parse_pull_request).collect(), sha))
}

fn pick_branch_pull_request(prs: Vec<PullRequest>, sha: &str) -> Option<PullRequest> {
    let own = || prs.iter().filter(|p| !p.cross_repo);
    own()
        .find(|p| matches!(p.state, PrState::Open | PrState::Draft))
        .or_else(|| own().find(|p| p.state == PrState::Merged && !sha.is_empty() && p.head_sha == sha))
        .cloned()
}

const WATCH_FIELDS: &str = "number,title,author,headRefName,baseRefName,isDraft,state,isCrossRepository,reviewDecision,statusCheckRollup,additions,deletions,changedFiles,comments,labels,updatedAt,url,mergeable,reviews,headRefOid";

/// What a watched pull request says now, and its line comments, as GitHub gives them.
pub fn watched_pull_request(token: &str, remote: &Remote, number: u64) -> anyhow::Result<(Value, Value)> {
    let (slug, n) = (remote.slug(), number.to_string());
    let out = run_gh(Some(token), &["pr", "view", &n, "-R", &slug, "--json", WATCH_FIELDS], None)?;
    Ok((serde_json::from_str(&out)?, api_pages(token, &format!("repos/{slug}/pulls/{number}/comments"))?))
}

/// A pull request with what [`crate::ecosystem`] needs to match it with others.
#[derive(Clone, Debug, PartialEq)]
pub struct RecentPr {
    pub pr: PullRequest,
    pub body: String,
    pub merged_at: Option<u64>,
}

/// The newest pull requests of a repository, with their descriptions.
pub fn recent_pull_requests(
    token: &str,
    remote: &Remote,
    filter: PrFilter,
    limit: usize,
) -> anyhow::Result<Vec<RecentPr>> {
    let (slug, limit, fields) = (remote.slug(), limit.to_string(), format!("{LIST_FIELDS},body,mergedAt"));
    let args = ["pr", "list", "-R", &slug, "--state", filter.state(), "-L", &limit, "--json", &fields];
    let list: Vec<Value> = serde_json::from_str(&run_gh(Some(token), &args, None)?)?;
    Ok(list
        .iter()
        .map(|v| RecentPr {
            pr: parse_pull_request(v),
            body: v["body"].as_str().unwrap_or_default().to_string(),
            merged_at: v["mergedAt"].as_str().and_then(crate::tracked::parse_time),
        })
        .collect())
}

/// Run `gh` on something named by its web address, on whichever repository it is. `gh`'s active
/// account is tried first, then each other account, so a private repository one of them can see
/// works.
fn run_gh_as_anyone(args: &[&str]) -> anyhow::Result<String> {
    let first = match run_gh(None, args, None) {
        Ok(out) => return Ok(out),
        Err(err) => err,
    };
    for login in accounts().unwrap_or_default().iter().skip(1) {
        if let Ok(token) = token(login)
            && let Ok(out) = run_gh(Some(&token), args, None)
        {
            return Ok(out);
        }
    }
    Err(first)
}

/// One pull request by its web address.
pub fn pull_request_at(url: &str) -> anyhow::Result<PullRequest> {
    let out = run_gh_as_anyone(&["pr", "view", url, "--json", LIST_FIELDS])?;
    Ok(parse_pull_request(&serde_json::from_str(&out)?))
}

/// A pull request's description, by its web address.
pub fn pull_request_body(url: &str) -> anyhow::Result<String> {
    let v: Value = serde_json::from_str(&run_gh_as_anyone(&["pr", "view", url, "--json", "body"])?)?;
    Ok(v["body"].as_str().unwrap_or_default().to_string())
}

/// A pull request's diff, by its web address.
pub fn pull_request_diff(url: &str) -> anyhow::Result<String> {
    run_gh_as_anyone(&["pr", "diff", url, "--color", "never"])
}

fn login(v: &Value) -> String {
    v["login"].as_str().unwrap_or("ghost").to_string()
}

pub fn parse_pull_request(v: &Value) -> PullRequest {
    let state = match (v["state"].as_str().unwrap_or("OPEN"), v["isDraft"].as_bool().unwrap_or(false)) {
        ("MERGED", _) => PrState::Merged,
        ("CLOSED", _) => PrState::Closed,
        (_, true) => PrState::Draft,
        _ => PrState::Open,
    };
    PullRequest {
        number: v["number"].as_u64().unwrap_or(0),
        title: v["title"].as_str().unwrap_or("").to_string(),
        author: login(&v["author"]),
        head: v["headRefName"].as_str().unwrap_or("").to_string(),
        head_sha: v["headRefOid"].as_str().unwrap_or("").to_string(),
        base: v["baseRefName"].as_str().unwrap_or("").to_string(),
        state,
        cross_repo: v["isCrossRepository"].as_bool().unwrap_or(false),
        review_decision: v["reviewDecision"].as_str().unwrap_or("").to_string(),
        checks: v["statusCheckRollup"].as_array().into_iter().flatten().map(parse_check).collect(),
        additions: v["additions"].as_u64().unwrap_or(0),
        deletions: v["deletions"].as_u64().unwrap_or(0),
        changed_files: v["changedFiles"].as_u64().unwrap_or(0),
        comments: v["comments"].as_array().map(Vec::len).unwrap_or(0),
        labels: v["labels"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|l| l["name"].as_str())
            .map(str::to_owned)
            .collect(),
        updated_at: v["updatedAt"].as_str().unwrap_or("").to_string(),
        url: v["url"].as_str().unwrap_or("").to_string(),
    }
}

/// A check run (Actions) or a commit status (other CI).
fn parse_check(v: &Value) -> Check {
    let upper = |key: &str| v[key].as_str().unwrap_or("").to_uppercase();
    let (name, state, status, url) = if v["__typename"] == "StatusContext" {
        let s = upper("state");
        let state = match s.as_str() {
            "SUCCESS" => ChecksState::Passing,
            "PENDING" | "EXPECTED" => ChecksState::Pending,
            _ => ChecksState::Failing,
        };
        (v["context"].as_str().unwrap_or("status"), state, s, v["targetUrl"].as_str())
    } else {
        let (status, conclusion) = (upper("status"), upper("conclusion"));
        let state = if status != "COMPLETED" {
            ChecksState::Pending
        } else {
            match conclusion.as_str() {
                "SUCCESS" | "NEUTRAL" | "SKIPPED" => ChecksState::Passing,
                _ => ChecksState::Failing,
            }
        };
        let shown = if status == "COMPLETED" { conclusion } else { status };
        (v["name"].as_str().unwrap_or("check"), state, shown, v["detailsUrl"].as_str())
    };
    Check { name: name.to_string(), state, status: title_case(&status), url: url.map(str::to_owned) }
}

/// `IN_PROGRESS` -> `In progress`.
pub fn title_case(text: &str) -> String {
    let lower = text.replace('_', " ").to_lowercase();
    let mut chars = lower.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// GitHub draws single line breaks inside pull request descriptions and comments as line breaks
/// (GFM's hard-break comment mode), while CommonMark collapses soft breaks into spaces. Turn every
/// soft break inside a Markdown text node into a CommonMark hard break (`  \n`) so `TextView`
/// matches GitHub online without touching code blocks, inline code, tables, HTML or existing hard
/// breaks.
pub fn comment_markdown(source: &str) -> String {
    if !source.contains(['\n', '\r']) {
        return source.to_string();
    }
    let mut options = markdown::ParseOptions::gfm();
    options.constructs.math_flow = true;
    let Ok(Ok(ast)) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| markdown::to_mdast(source, &options)))
    else {
        return source.to_string();
    };
    let mut insert_at = Vec::new();
    collect_soft_breaks(&ast, source, &mut insert_at);
    if insert_at.is_empty() {
        return source.to_string();
    }
    insert_at.sort_unstable();
    insert_at.dedup();
    let mut out = String::with_capacity(source.len() + insert_at.len() * 2);
    let mut last = 0;
    for at in insert_at {
        out.push_str(&source[last..at]);
        out.push_str("  ");
        last = at;
    }
    out.push_str(&source[last..]);
    out
}

fn collect_soft_breaks(node: &markdown::mdast::Node, source: &str, out: &mut Vec<usize>) {
    if let markdown::mdast::Node::Text(_) = node {
        if let Some(pos) = node.position()
            && let Some(slice) = source.get(pos.start.offset..pos.end.offset)
        {
            let bytes = slice.as_bytes();
            let mut i = 0;
            while i < bytes.len() {
                if bytes[i] == b'\r' {
                    out.push(pos.start.offset + i);
                    i += if bytes.get(i + 1) == Some(&b'\n') { 2 } else { 1 };
                } else if bytes[i] == b'\n' {
                    out.push(pos.start.offset + i);
                    i += 1;
                } else {
                    i += 1;
                }
            }
        }
        return;
    }
    if let Some(children) = node.children() {
        for child in children {
            collect_soft_breaks(child, source, out);
        }
    }
}

/// Something said on a pull request: a comment, or a review with its verdict.
#[derive(Clone, Debug, PartialEq)]
pub struct TimelineItem {
    pub author: String,
    pub body: String,
    pub at: String,
    /// For a review: `APPROVED`, `CHANGES_REQUESTED`, `COMMENTED`, `DISMISSED`.
    pub review: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Commit {
    pub sha: String,
    pub headline: String,
    pub author: String,
    pub at: String,
}

/// A comment on a line of the diff.
#[derive(Clone, Debug, PartialEq)]
pub struct LineComment {
    pub id: u64,
    pub path: String,
    /// The line on its side, or `None` when the code has moved on (an outdated comment).
    pub line: Option<u64>,
    /// `LEFT` (the base) or `RIGHT` (the change).
    pub side: String,
    pub author: String,
    pub body: String,
    pub at: String,
    pub reply_to: Option<u64>,
    /// The diff lines GitHub shows above the comment, ending at its line.
    pub diff_hunk: String,
}

#[derive(Clone, Debug)]
pub struct PrDetail {
    pub pr: PullRequest,
    pub body: String,
    pub created_at: String,
    /// `MERGEABLE`, `CONFLICTING` or `UNKNOWN`.
    pub mergeable: String,
    /// `CLEAN`, `BLOCKED`, `BEHIND`, `DIRTY`, `UNSTABLE`, `HAS_HOOKS`, `DRAFT`, `UNKNOWN`.
    pub merge_state: String,
    pub head_sha: String,
    pub timeline: Vec<TimelineItem>,
    pub commits: Vec<Commit>,
    pub line_comments: Vec<LineComment>,
    /// Which line comment threads are resolved, by their first comment.
    pub review_threads: Vec<ReviewThread>,
    /// How many commits the base branch has that the head doesn't (0 when unknown).
    pub behind_by: u64,
    /// The open pull requests based on this one's branch (empty when unknown).
    pub stacked: Vec<u64>,
    pub patch: String,
}

/// A line comment thread as GitHub's review threads see it, keyed by its first comment.
#[derive(Clone, Debug, PartialEq)]
pub struct ReviewThread {
    /// The GraphQL node id, for resolving it.
    pub id: String,
    /// The id of its first comment (`LineComment::id`).
    pub root: u64,
    pub resolved: bool,
}

impl PrDetail {
    pub fn thread_state(&self, root: u64) -> Option<&ReviewThread> {
        self.review_threads.iter().find(|t| t.root == root)
    }

    pub fn is_resolved(&self, root: u64) -> bool {
        self.thread_state(root).is_some_and(|t| t.resolved)
    }

    /// The line comment threads, first comment and replies, in the order they started.
    pub fn threads(&self) -> Vec<Vec<LineComment>> {
        crate::fix_prompt::threads(&self.line_comments)
    }

    /// The threads nobody has resolved yet.
    pub fn unresolved_threads(&self) -> Vec<Vec<LineComment>> {
        self.threads().into_iter().filter(|t| !self.is_resolved(t[0].id)).collect()
    }

    /// What merging with `method` means for the pull requests built on this one.
    pub fn stacked_note(&self, method: MergeMethod, merge_allowed: bool) -> Option<String> {
        if self.stacked.is_empty() {
            return None;
        }
        let one = self.stacked.len() == 1;
        let built = format!("{} {} built on this branch.", numbers(&self.stacked), if one { "is" } else { "are" });
        let rewrites = match method {
            MergeMethod::Merge => {
                let them = if one { "it" } else { "them" };
                return Some(format!("{built} Deleting the branch moves {them} to {} first.", self.pr.base));
            }
            MergeMethod::Squash => "Squashing",
            MergeMethod::Rebase => "Rebasing",
        };
        let they = if one { "it" } else { "they" };
        let instead = if merge_allowed { " A merge commit avoids this." } else { "" };
        Some(format!("{built} {rewrites} rewrites these commits, so {they} may show them again or conflict.{instead}"))
    }
}

/// `#4, #5`.
fn numbers(prs: &[u64]) -> String {
    prs.iter().map(|n| format!("#{n}")).collect::<Vec<_>>().join(", ")
}

const DETAIL_FIELDS: &str = "number,title,author,headRefName,baseRefName,isDraft,state,isCrossRepository,reviewDecision,statusCheckRollup,additions,deletions,changedFiles,comments,labels,updatedAt,url,body,createdAt,mergeable,mergeStateStatus,reviews,commits,headRefOid";

/// Destination shown before publishing. Do not store credentials in UI state.
#[derive(Clone)]
pub struct Destination {
    pub remote: Remote,
    pub login: String,
    pub base: String,
    pub head: crate::delivery::Head,
}

impl Destination {
    pub fn load(root: &Path, chosen: Option<String>) -> anyhow::Result<Self> {
        let head = crate::delivery::Head::read(root)?;
        anyhow::ensure!(!head.sha.is_empty(), "Make a commit first.");
        let remote = remote(root)?.context("No GitHub remote for this project")?;
        let (login, info) = if let Some(login) = chosen {
            let info = repo_info(&token(&login)?, &remote)?;
            (login, info)
        } else {
            let (login, _, info) = pick_account(&accounts()?, &remote)?;
            (login, info)
        };
        anyhow::ensure!(info.can_push, "{login} cannot push to {}", remote.slug());
        Ok(Self { remote, login, base: info.default_branch, head })
    }

    pub fn publish(&self, root: &Path, branch: &str, title: &str, body: &str) -> anyhow::Result<u64> {
        anyhow::ensure!(!title.trim().is_empty(), "Give the pull request a title.");
        anyhow::ensure!(!branch.is_empty() && branch != self.base, "Choose a branch other than {}.", self.base);
        anyhow::ensure!(remote(root)?.as_ref() == Some(&self.remote), "The GitHub remote changed. Reopen the dialog.");
        let name = self.remote.name.as_str();
        let urls = git(root, None, &["remote", "get-url", "--push", "--all", "--", name])?;
        let expected = (&self.remote.host, &self.remote.owner, &self.remote.repo);
        anyhow::ensure!(
            urls.lines().count() == 1
                && parse_remote_url(urls.trim()).as_ref().is_some_and(|(h, o, r)| (h, o, r) == expected),
            "The push URL differs from the displayed destination. Check the remote in Git."
        );
        let token = token(&self.login)?;
        self.push_reviewed(root, branch, Some(&token))?;
        let payload = json!({"head":branch,"base":self.base,"title":title.trim(),"body":body});
        let result =
            api(&token, "POST", &format!("repos/{}/pulls", self.remote.slug()), Some(&payload)).with_context(|| {
                format!("Pushed {branch}, but GitHub did not confirm the PR. Check the GitHub tab before retrying")
            })?;
        result["number"].as_u64().context("Missing PR number in GitHub reply")
    }

    fn push_reviewed(&self, root: &Path, branch: &str, token: Option<&str>) -> anyhow::Result<()> {
        let current = crate::delivery::Head::read(root)?;
        // A failed push may have already created the requested branch.
        if current.branch != branch || current.sha != self.head.sha {
            self.head.switch(root, branch)?;
        }
        // Push the reviewed SHA, even if another thread commits concurrently.
        let spec = format!("{}:refs/heads/{branch}", self.head.sha);
        let out = git_command(root, token)
            .env(
                "ASKPASS_REASON",
                format!("Push branch {branch} to {} for the pull request requested in TJ.", self.remote.slug()),
            )
            .args(["push", "--no-follow-tags", "--", &self.remote.name, &spec])
            .output()?;
        if !out.status.success() {
            return Err(failure("git push", &out));
        }
        Ok(())
    }
}

/// Lightweight snapshot polled while a pull request's checks are running or mergeability is
/// being calculated (one `gh pr view` call instead of re-reading diff, comments, and compare).
#[derive(Clone, Debug, PartialEq)]
pub struct PrCheckStatus {
    pub state: PrState,
    pub checks: Vec<Check>,
    pub review_decision: String,
    pub mergeable: String,
    pub merge_state: String,
    pub head_sha: String,
}

const CHECKS_FIELDS: &str = "state,isDraft,statusCheckRollup,reviewDecision,mergeable,mergeStateStatus,headRefOid";

pub fn pull_request_checks(token: &str, remote: &Remote, number: u64) -> anyhow::Result<PrCheckStatus> {
    let (slug, n) = (remote.slug(), number.to_string());
    let out = run_gh(Some(token), &["pr", "view", &n, "-R", &slug, "--json", CHECKS_FIELDS], None)?;
    let v: Value = serde_json::from_str(&out)?;
    Ok(parse_check_status(&v))
}

pub fn parse_check_status(v: &Value) -> PrCheckStatus {
    let state = match (v["state"].as_str().unwrap_or("OPEN"), v["isDraft"].as_bool().unwrap_or(false)) {
        ("MERGED", _) => PrState::Merged,
        ("CLOSED", _) => PrState::Closed,
        (_, true) => PrState::Draft,
        _ => PrState::Open,
    };
    PrCheckStatus {
        state,
        checks: v["statusCheckRollup"].as_array().into_iter().flatten().map(parse_check).collect(),
        review_decision: v["reviewDecision"].as_str().unwrap_or("").to_string(),
        mergeable: v["mergeable"].as_str().unwrap_or("UNKNOWN").to_string(),
        merge_state: v["mergeStateStatus"].as_str().unwrap_or("UNKNOWN").to_string(),
        head_sha: v["headRefOid"].as_str().unwrap_or("").to_string(),
    }
}

pub fn pull_request(token: &str, remote: &Remote, number: u64) -> anyhow::Result<PrDetail> {
    let (slug, n) = (remote.slug(), number.to_string());
    let out = run_gh(Some(token), &["pr", "view", &n, "-R", &slug, "--json", DETAIL_FIELDS], None)?;
    let v: Value = serde_json::from_str(&out)?;
    let patch = run_gh(Some(token), &["pr", "diff", &n, "-R", &slug, "--color", "never"], None).unwrap_or_default();
    let comments = api_pages(token, &format!("repos/{slug}/pulls/{number}/comments"))?;
    let mut detail = parse_detail(&v, &comments, patch);
    // These are extras: without them every thread shows as open, there's no Update branch, and
    // no word of the pull requests built on this one (merging looks for those again).
    detail.review_threads = review_threads(token, remote, number).unwrap_or_default();
    if matches!(detail.pr.state, PrState::Open | PrState::Draft) && !detail.head_sha.is_empty() {
        detail.behind_by = behind_by(token, remote, &detail.pr.base, &detail.head_sha).unwrap_or(0);
    }
    // A fork's branch can't be a base here, though its name may match one that is.
    if matches!(detail.pr.state, PrState::Open | PrState::Draft) && !detail.pr.cross_repo {
        detail.stacked =
            api(token, "GET", &stacked_path(&slug, &detail.pr.head), None).map(|v| pr_numbers(&v)).unwrap_or_default();
    }
    Ok(detail)
}

/// Every page of a REST list, as one array.
fn api_pages(token: &str, path: &str) -> anyhow::Result<Value> {
    const PER_PAGE: usize = 100;
    let mut all = Vec::new();
    for page in 1.. {
        let sep = if path.contains('?') { '&' } else { '?' };
        let v = api(token, "GET", &format!("{path}{sep}per_page={PER_PAGE}&page={page}"), None)?;
        let items = match v {
            Value::Array(items) => items,
            _ => break,
        };
        let full = items.len() == PER_PAGE;
        all.extend(items);
        if !full || page >= 50 {
            break;
        }
    }
    Ok(Value::Array(all))
}

const THREADS_QUERY: &str = "query($owner: String!, $name: String!, $number: Int!, $after: String) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      reviewThreads(first: 100, after: $after) {
        pageInfo { hasNextPage endCursor }
        nodes { id isResolved comments(first: 1) { nodes { databaseId } } }
      }
    }
  }
}";

/// Whether each line comment thread is resolved (GraphQL only; REST doesn't say).
pub fn review_threads(token: &str, remote: &Remote, number: u64) -> anyhow::Result<Vec<ReviewThread>> {
    let mut threads = Vec::new();
    let mut after: Option<String> = None;
    for _ in 0..20 {
        let query = format!("query={THREADS_QUERY}");
        let (owner, name, num) =
            (format!("owner={}", remote.owner), format!("name={}", remote.repo), format!("number={number}"));
        let mut args = vec!["api", "graphql", "-f", &query, "-f", &owner, "-f", &name, "-F", &num];
        let cursor = after.as_ref().map(|a| format!("after={a}"));
        if let Some(cursor) = &cursor {
            args.extend(["-f", cursor]);
        }
        let v: Value = serde_json::from_str(&run_gh(Some(token), &args, None)?)?;
        let page = &v["data"]["repository"]["pullRequest"]["reviewThreads"];
        threads.extend(parse_review_threads(page));
        match (page["pageInfo"]["hasNextPage"].as_bool(), page["pageInfo"]["endCursor"].as_str()) {
            (Some(true), Some(end)) => after = Some(end.to_string()),
            _ => break,
        }
    }
    Ok(threads)
}

pub fn parse_review_threads(page: &Value) -> Vec<ReviewThread> {
    page["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| {
            Some(ReviewThread {
                id: t["id"].as_str()?.to_string(),
                root: t["comments"]["nodes"][0]["databaseId"].as_u64()?,
                resolved: t["isResolved"].as_bool().unwrap_or(false),
            })
        })
        .collect()
}

/// Resolve a line comment thread, or open it again.
pub fn set_resolved(token: &str, thread_id: &str, resolved: bool) -> anyhow::Result<()> {
    let mutation = if resolved { "resolveReviewThread" } else { "unresolveReviewThread" };
    let query =
        format!("query=mutation($id: ID!) {{ {mutation}(input: {{threadId: $id}}) {{ thread {{ isResolved }} }} }}");
    let id = format!("id={thread_id}");
    run_gh(Some(token), &["api", "graphql", "-f", &query, "-f", &id], None)?;
    Ok(())
}

/// How many commits `base` has that `head_sha` doesn't.
pub fn behind_by(token: &str, remote: &Remote, base: &str, head_sha: &str) -> anyhow::Result<u64> {
    // Page 2 leaves out the changed files, which page 1 lists in full (a megabyte, on a big
    // pull request); the counts come on every page.
    let v = api(token, "GET", &format!("repos/{}/compare/{base}...{head_sha}?per_page=1&page=2", remote.slug()), None)?;
    Ok(v["behind_by"].as_u64().unwrap_or(0))
}

/// Merge the base branch into the pull request's branch on GitHub, like its Update branch
/// button. Refuses if the branch moved since `head_sha` was read.
pub fn update_branch(token: &str, remote: &Remote, number: u64, head_sha: &str) -> anyhow::Result<()> {
    let mut body = json!({});
    if !head_sha.is_empty() {
        body["expected_head_sha"] = json!(head_sha);
    }
    api(token, "PUT", &format!("repos/{}/pulls/{number}/update-branch", remote.slug()), Some(&body))?;
    Ok(())
}

pub fn parse_detail(v: &Value, line_comments: &Value, patch: String) -> PrDetail {
    let mut timeline: Vec<TimelineItem> = v["comments"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| TimelineItem {
            author: login(&c["author"]),
            body: c["body"].as_str().unwrap_or("").to_string(),
            at: c["createdAt"].as_str().unwrap_or("").to_string(),
            review: None,
        })
        .collect();
    timeline.extend(v["reviews"].as_array().into_iter().flatten().filter_map(|r| {
        let state = r["state"].as_str().unwrap_or("COMMENTED").to_string();
        let body = r["body"].as_str().unwrap_or("").to_string();
        // A review that's only line comments says nothing here; its comments show on the diff.
        (state != "COMMENTED" || !body.trim().is_empty() || state == "PENDING").then(|| TimelineItem {
            author: login(&r["author"]),
            body,
            at: r["submittedAt"].as_str().unwrap_or("").to_string(),
            review: Some(state),
        })
    }));
    timeline.sort_by(|a, b| a.at.cmp(&b.at));
    let commits = v["commits"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| Commit {
            sha: c["oid"].as_str().unwrap_or("").to_string(),
            headline: c["messageHeadline"].as_str().unwrap_or("").to_string(),
            author: c["authors"][0]["login"]
                .as_str()
                .filter(|l| !l.is_empty())
                .or_else(|| c["authors"][0]["name"].as_str())
                .unwrap_or("")
                .to_string(),
            at: c["committedDate"].as_str().unwrap_or("").to_string(),
        })
        .collect();
    PrDetail {
        pr: parse_pull_request(v),
        body: v["body"].as_str().unwrap_or("").to_string(),
        created_at: v["createdAt"].as_str().unwrap_or("").to_string(),
        mergeable: v["mergeable"].as_str().unwrap_or("UNKNOWN").to_string(),
        merge_state: v["mergeStateStatus"].as_str().unwrap_or("UNKNOWN").to_string(),
        head_sha: v["headRefOid"].as_str().unwrap_or("").to_string(),
        timeline,
        commits,
        line_comments: parse_line_comments(line_comments),
        review_threads: Vec::new(),
        behind_by: 0,
        stacked: Vec::new(),
        patch,
    }
}

pub fn parse_line_comments(v: &Value) -> Vec<LineComment> {
    v.as_array()
        .into_iter()
        .flatten()
        .map(|c| LineComment {
            id: c["id"].as_u64().unwrap_or(0),
            path: c["path"].as_str().unwrap_or("").to_string(),
            line: c["line"].as_u64(),
            side: c["side"].as_str().unwrap_or("RIGHT").to_string(),
            author: login(&c["user"]),
            body: c["body"].as_str().unwrap_or("").to_string(),
            at: c["created_at"].as_str().unwrap_or("").to_string(),
            reply_to: c["in_reply_to_id"].as_u64(),
            diff_hunk: c["diff_hunk"].as_str().unwrap_or("").to_string(),
        })
        .collect()
}

/// What a review says overall.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReviewEvent {
    Comment,
    Approve,
    RequestChanges,
}

impl ReviewEvent {
    fn api_name(self) -> &'static str {
        match self {
            ReviewEvent::Comment => "COMMENT",
            ReviewEvent::Approve => "APPROVE",
            ReviewEvent::RequestChanges => "REQUEST_CHANGES",
        }
    }
}

/// A line comment written in TJ, sent with the review.
#[derive(Clone, Debug, PartialEq)]
pub struct DraftComment {
    pub path: String,
    /// `LEFT` or `RIGHT`.
    pub side: String,
    pub start_line: u64,
    pub line: u64,
    pub body: String,
}

pub fn review_body(event: ReviewEvent, body: &str, commit: &str, drafts: &[DraftComment]) -> Value {
    let comments: Vec<Value> = drafts
        .iter()
        .map(|d| {
            let mut c = json!({ "path": d.path, "side": d.side, "line": d.line, "body": d.body });
            if d.start_line < d.line {
                c["start_line"] = json!(d.start_line);
                c["start_side"] = json!(d.side);
            }
            c
        })
        .collect();
    let mut review = json!({ "event": event.api_name(), "comments": comments });
    if !body.trim().is_empty() {
        review["body"] = json!(body);
    }
    if !commit.is_empty() {
        review["commit_id"] = json!(commit);
    }
    review
}

pub fn submit_review(
    token: &str,
    remote: &Remote,
    number: u64,
    event: ReviewEvent,
    body: &str,
    commit: &str,
    drafts: &[DraftComment],
) -> anyhow::Result<()> {
    if event != ReviewEvent::Approve && body.trim().is_empty() && drafts.is_empty() {
        bail!("Write something first: a review needs a comment or a line comment.");
    }
    let path = format!("repos/{}/pulls/{number}/reviews", remote.slug());
    api(token, "POST", &path, Some(&review_body(event, body, commit, drafts)))?;
    Ok(())
}

pub fn comment(token: &str, remote: &Remote, number: u64, body: &str) -> anyhow::Result<()> {
    if body.trim().is_empty() {
        bail!("The comment is empty.");
    }
    api(token, "POST", &format!("repos/{}/issues/{number}/comments", remote.slug()), Some(&json!({ "body": body })))?;
    Ok(())
}

/// Reply on a line comment's thread.
pub fn reply(token: &str, remote: &Remote, number: u64, to: u64, body: &str) -> anyhow::Result<()> {
    if body.trim().is_empty() {
        bail!("The reply is empty.");
    }
    let path = format!("repos/{}/pulls/{number}/comments/{to}/replies", remote.slug());
    api(token, "POST", &path, Some(&json!({ "body": body })))?;
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeMethod {
    Squash,
    Merge,
    Rebase,
}

impl MergeMethod {
    pub const ALL: [MergeMethod; 3] = [MergeMethod::Squash, MergeMethod::Merge, MergeMethod::Rebase];

    /// The method the merge button starts on: the one last picked for the project if the
    /// repository still allows it, else the first it allows.
    pub fn initial(last: Option<MergeMethod>, info: &RepoInfo) -> MergeMethod {
        last.filter(|m| m.allowed(info))
            .or_else(|| MergeMethod::ALL.into_iter().find(|m| m.allowed(info)))
            .unwrap_or(MergeMethod::Squash)
    }

    pub fn label(self) -> &'static str {
        match self {
            MergeMethod::Squash => "Squash and merge",
            MergeMethod::Merge => "Create a merge commit",
            MergeMethod::Rebase => "Rebase and merge",
        }
    }

    pub fn allowed(self, info: &RepoInfo) -> bool {
        match self {
            MergeMethod::Squash => info.allow_squash,
            MergeMethod::Merge => info.allow_merge,
            MergeMethod::Rebase => info.allow_rebase,
        }
    }

    fn api_name(self) -> &'static str {
        match self {
            MergeMethod::Squash => "squash",
            MergeMethod::Merge => "merge",
            MergeMethod::Rebase => "rebase",
        }
    }
}

/// A branch name as part of a URL: everything but `/` and the unreserved characters escaped.
fn escape_branch(branch: &str) -> String {
    let mut out = String::with_capacity(branch.len());
    for b in branch.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// The API path listing the open pull requests based on `branch`.
fn stacked_path(slug: &str, branch: &str) -> String {
    format!("repos/{slug}/pulls?state=open&base={}&per_page=100", escape_branch(branch))
}

fn pr_numbers(list: &Value) -> Vec<u64> {
    list.as_array().into_iter().flatten().filter_map(|pr| pr["number"].as_u64()).collect()
}

/// What happened after a merge went through on GitHub.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Merged {
    /// The pull requests built on the merged one, now based on its base.
    pub moved: Vec<u64>,
    /// Why the branch wasn't deleted, though asked to.
    pub kept: Option<String>,
}

impl Merged {
    /// What to tell the user, and whether all of it worked. `tidied` is what
    /// `tidy_after_merge` said, if it ran.
    pub fn message(&self, pr: &PullRequest, tidied: Option<&anyhow::Result<String>>) -> (bool, String) {
        let mut text = format!("Merged #{}", pr.number);
        match &self.kept {
            Some(why) => text.push_str(&format!(", but kept the branch because {}.", why.trim_end_matches('.'))),
            None => text.push('.'),
        }
        if !self.moved.is_empty() {
            text.push_str(&format!(" Moved {} to {}.", numbers(&self.moved), pr.base));
        }
        match tidied {
            Some(Ok(said)) if !said.is_empty() => text.push_str(&format!(" {said}")),
            Some(Err(err)) => text.push_str(&format!(" But locally: {err:#}")),
            _ => {}
        }
        (self.kept.is_none() && !matches!(tidied, Some(Err(_))), text)
    }
}

/// Delete a merged pull request's branch. GitHub closes the open pull requests based on a
/// branch deleted through the API, so those move to the merged one's base first; if one can't,
/// the branch stays.
fn delete_merged_branch(
    slug: &str,
    pr: &PullRequest,
    mut api: impl FnMut(&str, &str, Option<&Value>) -> anyhow::Result<Value>,
) -> Merged {
    let mut merged = Merged::default();
    let stacked = match api("GET", &stacked_path(slug, &pr.head), None) {
        Ok(list) => pr_numbers(&list),
        Err(err) => {
            merged.kept = Some(format!("TJ couldn't check for pull requests built on it: {err:#}"));
            return merged;
        }
    };
    for number in stacked {
        if let Err(err) = api("PATCH", &format!("repos/{slug}/pulls/{number}"), Some(&json!({ "base": pr.base }))) {
            merged.kept = Some(format!("#{number} is built on it and couldn't be moved to {}: {err:#}", pr.base));
            return merged;
        }
        merged.moved.push(number);
    }
    // Already gone (the repository deletes merged branches) is fine.
    let _ = api("DELETE", &format!("repos/{slug}/git/refs/heads/{}", escape_branch(&pr.head)), None);
    merged
}

/// Merge on GitHub (nothing local changes), then delete the head branch if asked and it lives
/// in this repository. An error means it wasn't merged; trouble after that is in `Merged`.
pub fn merge(
    token: &str,
    remote: &Remote,
    pr: &PullRequest,
    method: MergeMethod,
    head_sha: &str,
    delete_branch: bool,
) -> anyhow::Result<Merged> {
    let slug = remote.slug();
    let mut body = json!({ "merge_method": method.api_name() });
    if !head_sha.is_empty() {
        // Refuse if someone pushed since the page was loaded.
        body["sha"] = json!(head_sha);
    }
    api(token, "PUT", &format!("repos/{slug}/pulls/{}/merge", pr.number), Some(&body))?;
    if !delete_branch || pr.cross_repo || pr.head.is_empty() {
        return Ok(Merged::default());
    }
    Ok(delete_merged_branch(&slug, pr, |method, path, body| api(token, method, path, body)))
}

pub fn set_ready(token: &str, remote: &Remote, number: u64) -> anyhow::Result<()> {
    run_gh(Some(token), &["pr", "ready", &number.to_string(), "-R", &remote.slug()], None)?;
    Ok(())
}

/// Close a pull request without merging it, or reopen a closed one.
pub fn set_open(token: &str, remote: &Remote, number: u64, open: bool) -> anyhow::Result<()> {
    let body = json!({ "state": if open { "open" } else { "closed" } });
    api(token, "PATCH", &format!("repos/{}/pulls/{number}", remote.slug()), Some(&body))?;
    Ok(())
}

/// The last line the patch shows for its last file: `(on the old side, line number)`. That's
/// where the diff ends, so the review box goes under it. `None` when the last file has no
/// hunks (binary, or only renamed).
pub fn last_patch_line(patch: &str) -> Option<(bool, u64)> {
    let section = match patch.rfind("\ndiff --git ") {
        Some(at) => &patch[at + 1..],
        None => patch,
    };
    let (mut old, mut new, mut last, mut in_hunk) = (0u64, 0u64, None, false);
    for line in section.lines() {
        if let Some(rest) = line.strip_prefix("@@ -") {
            // "@@ -a,b +c,d @@": the first line of each side.
            let mut parts = rest.split(' ');
            let start = |part: Option<&str>| -> Option<u64> { part?.split(',').next()?.parse().ok() };
            old = start(parts.next())?;
            new = start(parts.next().map(|p| p.trim_start_matches('+')))?;
            in_hunk = true;
            continue;
        }
        if !in_hunk {
            continue;
        }
        match line.as_bytes().first() {
            Some(b'+') => {
                last = Some((false, new));
                new += 1;
            }
            Some(b'-') => {
                last = Some((true, old));
                old += 1;
            }
            Some(b'\\') => {}
            _ => {
                last = Some((false, new));
                old += 1;
                new += 1;
            }
        }
    }
    last
}

// ---------- the local clone ----------

#[derive(Clone, Debug, Default, PartialEq)]
pub struct LocalStatus {
    /// The checked-out branch; `None` on a detached HEAD.
    pub branch: Option<String>,
    pub upstream: Option<String>,
    pub ahead: u64,
    pub behind: u64,
    /// Files with uncommitted changes.
    pub dirty: usize,
}

pub fn local_status(root: &Path) -> anyhow::Result<LocalStatus> {
    Ok(parse_status(&git(root, None, &["--no-optional-locks", "status", "--porcelain=v2", "--branch"])?))
}

pub fn parse_status(text: &str) -> LocalStatus {
    let mut status = LocalStatus::default();
    for line in text.lines() {
        if let Some(head) = line.strip_prefix("# branch.head ") {
            status.branch = (head != "(detached)").then(|| head.to_string());
        } else if let Some(up) = line.strip_prefix("# branch.upstream ") {
            status.upstream = Some(up.to_string());
        } else if let Some(ab) = line.strip_prefix("# branch.ab ") {
            let mut parts = ab.split_whitespace();
            status.ahead = parts.next().and_then(|a| a.trim_start_matches('+').parse().ok()).unwrap_or(0);
            status.behind = parts.next().and_then(|b| b.trim_start_matches('-').parse().ok()).unwrap_or(0);
        } else if !line.starts_with('#') && !line.is_empty() && !line.starts_with("! ") {
            status.dirty += 1;
        }
    }
    status
}

#[derive(Clone, Debug, PartialEq)]
pub struct Branch {
    /// The local name (for a remote-only branch, its name without the remote).
    pub name: String,
    /// Only on the remote; switching to it creates a local branch that tracks it.
    pub remote_only: bool,
    pub updated: i64,
    pub subject: String,
}

/// Local branches and the remote's, newest first; a remote branch with a local one is listed once.
pub fn branches(root: &Path, remote: &str) -> anyhow::Result<Vec<Branch>> {
    let out = git(
        root,
        None,
        &[
            "for-each-ref",
            "--format=%(refname)%00%(committerdate:unix)%00%(subject)",
            "refs/heads",
            &format!("refs/remotes/{remote}"),
        ],
    )?;
    Ok(parse_branches(&out, remote))
}

pub fn parse_branches(text: &str, remote: &str) -> Vec<Branch> {
    let remote_prefix = format!("refs/remotes/{remote}/");
    let mut local = Vec::new();
    let mut remote_branches = Vec::new();
    for line in text.lines() {
        let mut parts = line.split('\0');
        let (Some(refname), Some(time), subject) = (parts.next(), parts.next(), parts.next().unwrap_or("")) else {
            continue;
        };
        let updated = time.parse().unwrap_or(0);
        if let Some(name) = refname.strip_prefix("refs/heads/") {
            local.push(Branch { name: name.into(), remote_only: false, updated, subject: subject.into() });
        } else if let Some(name) = refname.strip_prefix(&remote_prefix)
            && name != "HEAD"
        {
            remote_branches.push(Branch { name: name.into(), remote_only: true, updated, subject: subject.into() });
        }
    }
    remote_branches.retain(|r| !local.iter().any(|l| l.name == r.name));
    local.extend(remote_branches);
    local.sort_by_key(|b| std::cmp::Reverse(b.updated));
    local
}

pub fn fetch(root: &Path, token: Option<&str>, remote: &str) -> anyhow::Result<()> {
    git(root, token, &["fetch", "--prune", "--quiet", remote])?;
    Ok(())
}

/// Fast-forward the checked-out branch to its upstream. A branch that has diverged is left
/// alone, with a message saying so.
pub fn pull(root: &Path, token: Option<&str>) -> anyhow::Result<()> {
    match git(root, token, &["pull", "--ff-only", "--quiet"]) {
        Ok(_) => Ok(()),
        Err(err) if err.to_string().contains("ast-forward") || err.to_string().contains("diverg") => {
            bail!(
                "Your branch and its upstream have both moved on; pull can't fast-forward. Rebase or merge in a terminal."
            )
        }
        Err(err) => Err(err),
    }
}

/// Push the checked-out branch, setting its upstream on the first push.
pub fn push(root: &Path, token: Option<&str>, remote: &str, status: &LocalStatus) -> anyhow::Result<()> {
    let Some(branch) = &status.branch else { bail!("Nothing to push from a detached HEAD.") };
    if status.upstream.is_some() {
        git(root, token, &["push", "--quiet"])?;
    } else {
        git(root, token, &["push", "--quiet", "-u", remote, branch])?;
    }
    Ok(())
}

pub fn switch(root: &Path, remote: &str, branch: &Branch) -> anyhow::Result<()> {
    if branch.remote_only {
        git(root, None, &["switch", "--quiet", "--track", &format!("{remote}/{}", branch.name)])?;
    } else {
        git(root, None, &["switch", "--quiet", &branch.name])?;
    }
    Ok(())
}

/// The local branch a pull request is checked out as: its own name when it's in this
/// repository, `pr-<n>` for a fork's.
pub fn local_branch_for(pr: &PullRequest) -> String {
    if pr.cross_repo { format!("pr-{}", pr.number) } else { pr.head.clone() }
}

/// Check out a pull request's branch from the project's remote, fast-forwarding a local copy.
pub fn checkout(root: &Path, token: Option<&str>, remote: &str, pr: &PullRequest) -> anyhow::Result<String> {
    let local = local_branch_for(pr);
    let tracking = if pr.cross_repo {
        let tracking = format!("refs/remotes/{remote}/pr/{}", pr.number);
        git(root, token, &["fetch", "--quiet", remote, &format!("+refs/pull/{}/head:{tracking}", pr.number)])?;
        format!("{remote}/pr/{}", pr.number)
    } else {
        git(
            root,
            token,
            &["fetch", "--quiet", remote, &format!("+refs/heads/{0}:refs/remotes/{remote}/{0}", pr.head)],
        )?;
        format!("{remote}/{}", pr.head)
    };
    let exists = git(root, None, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{local}")]).is_ok();
    if exists {
        git(root, None, &["switch", "--quiet", &local])?;
        if git(root, None, &["merge", "--ff-only", "--quiet", &tracking]).is_err() {
            bail!("Switched to {local}, but it has commits the pull request doesn't, so it wasn't updated.");
        }
    } else {
        git(root, None, &["switch", "--quiet", "-c", &local, "--track", &tracking])?;
    }
    Ok(local)
}

/// After a merge (and a fetch): move off the pull request's branch onto its base, fast-forward
/// the base to the remote's, and (`drop_branch`) delete the pull request's local branch when
/// it holds nothing beyond what was merged (`head_sha`). Returns what it did, for the message.
/// Nothing is forced: a dirty tree, a base with commits of its own, or a branch with commits
/// the pull request didn't have are left alone and said so.
pub fn tidy_after_merge(
    root: &Path,
    remote: &str,
    pr: &PullRequest,
    head_sha: &str,
    drop_branch: bool,
) -> anyhow::Result<String> {
    let (local, base) = (local_branch_for(pr), pr.base.as_str());
    let tracking = format!("refs/remotes/{remote}/{base}");
    let has =
        |branch: &str| git(root, None, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")]).is_ok();
    let mut done = Vec::new();
    let status = local_status(root)?;
    let mut current = status.branch.clone();
    if current.as_deref() == Some(local.as_str()) {
        if status.dirty > 0 {
            bail!("staying on {local}: it has uncommitted changes.");
        }
        if has(base) {
            git(root, None, &["switch", "--quiet", base])?;
        } else {
            git(root, None, &["switch", "--quiet", "--track", &format!("{remote}/{base}")])?;
        }
        done.push(format!("Switched to {base}"));
        current = Some(base.to_string());
    }
    if current.as_deref() == Some(base) {
        match git(root, None, &["merge", "--ff-only", "--quiet", &tracking]) {
            Ok(_) => done.push(format!("{base} is up to date")),
            Err(_) => done.push(format!("{base} has commits {remote} doesn't, so it wasn't updated")),
        }
    } else if has(base) {
        // Not checked out: fast-forward the ref itself (a local fetch refuses anything else).
        match git(root, None, &["fetch", "--quiet", ".", &format!("{tracking}:refs/heads/{base}")]) {
            Ok(_) => done.push(format!("{base} is up to date")),
            Err(_) => done.push(format!("{base} has commits {remote} doesn't, so it wasn't updated")),
        }
    }
    if drop_branch && local != base && has(&local) {
        // Safe when the branch's tip is part of what was merged; with a squash or rebase merge
        // that's only the head commit, so without it fall back to the base.
        let merged = if head_sha.is_empty() { tracking.as_str() } else { head_sha };
        let branch_ref = format!("refs/heads/{local}");
        if git(root, None, &["merge-base", "--is-ancestor", &branch_ref, merged]).is_err() {
            done.push(format!("kept {local}: it has commits the pull request didn't"));
        } else if git(root, None, &["branch", "--quiet", "-D", &local]).is_ok() {
            done.push(format!("deleted {local}"));
        } else {
            done.push(format!("couldn't delete {local} (checked out in another worktree?)"));
        }
    }
    Ok(match done.join(", ") {
        text if text.is_empty() => String::new(),
        text => format!("{text}."),
    })
}

// ---------- actions ----------

/// Which workflow runs the Actions page lists.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RunFilter {
    #[default]
    All,
    Running,
    Failed,
}

impl RunFilter {
    pub const ALL: [RunFilter; 3] = [RunFilter::All, RunFilter::Running, RunFilter::Failed];

    pub fn label(self) -> &'static str {
        match self {
            RunFilter::All => "All",
            RunFilter::Running => "Running",
            RunFilter::Failed => "Failed",
        }
    }

    /// The API's `status` query for it.
    fn status(self) -> Option<&'static str> {
        match self {
            RunFilter::All => None,
            RunFilter::Running => Some("in_progress"),
            RunFilter::Failed => Some("failure"),
        }
    }
}

/// Where a run, job or step stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunState {
    Queued,
    Running,
    Passed,
    Failed,
    Cancelled,
    Skipped,
}

impl RunState {
    /// From the API's `status` and `conclusion`.
    pub fn of(status: &str, conclusion: &str) -> RunState {
        match status {
            "completed" => match conclusion {
                "success" | "neutral" => RunState::Passed,
                "cancelled" => RunState::Cancelled,
                "skipped" | "stale" => RunState::Skipped,
                _ => RunState::Failed,
            },
            "in_progress" => RunState::Running,
            _ => RunState::Queued,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            RunState::Queued => "Queued",
            RunState::Running => "In progress",
            RunState::Passed => "Success",
            RunState::Failed => "Failure",
            RunState::Cancelled => "Cancelled",
            RunState::Skipped => "Skipped",
        }
    }

    /// Still going: queued or running.
    pub fn active(self) -> bool {
        matches!(self, RunState::Queued | RunState::Running)
    }
}

/// A run of a workflow.
#[derive(Clone, Debug, PartialEq)]
pub struct WorkflowRun {
    pub id: u64,
    /// The run's number within its workflow (`#126`).
    pub number: u64,
    pub attempt: u64,
    pub workflow: String,
    /// What GitHub shows as its title: the commit headline or the pull request's title.
    pub title: String,
    /// `push`, `pull_request`, `schedule`, `workflow_dispatch`, …
    pub event: String,
    pub branch: String,
    pub sha: String,
    pub actor: String,
    pub state: RunState,
    pub started_at: String,
    pub updated_at: String,
    pub url: String,
}

pub fn workflow_runs(token: &str, remote: &Remote, filter: RunFilter) -> anyhow::Result<Vec<WorkflowRun>> {
    let mut path = format!("repos/{}/actions/runs?per_page=50", remote.slug());
    if let Some(status) = filter.status() {
        path.push_str(&format!("&status={status}"));
    }
    Ok(parse_runs(&api(token, "GET", &path, None)?))
}

/// One run, by its id.
pub fn workflow_run(token: &str, remote: &Remote, run: u64) -> anyhow::Result<WorkflowRun> {
    Ok(parse_run(&api(token, "GET", &format!("repos/{}/actions/runs/{run}", remote.slug()), None)?))
}

pub fn parse_runs(v: &Value) -> Vec<WorkflowRun> {
    v["workflow_runs"].as_array().into_iter().flatten().map(parse_run).collect()
}

fn parse_run(v: &Value) -> WorkflowRun {
    let text = |key: &str| v[key].as_str().unwrap_or("").to_string();
    WorkflowRun {
        id: v["id"].as_u64().unwrap_or(0),
        number: v["run_number"].as_u64().unwrap_or(0),
        attempt: v["run_attempt"].as_u64().unwrap_or(1),
        workflow: text("name"),
        title: text("display_title"),
        event: text("event"),
        branch: text("head_branch"),
        sha: text("head_sha"),
        actor: login(if v["triggering_actor"].is_object() { &v["triggering_actor"] } else { &v["actor"] }),
        state: RunState::of(v["status"].as_str().unwrap_or(""), v["conclusion"].as_str().unwrap_or("")),
        started_at: v["run_started_at"].as_str().or(v["created_at"].as_str()).unwrap_or("").to_string(),
        updated_at: text("updated_at"),
        url: text("html_url"),
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Step {
    pub name: String,
    pub state: RunState,
    pub started_at: String,
    pub completed_at: String,
}

/// A job of a run, with its steps.
#[derive(Clone, Debug, PartialEq)]
pub struct Job {
    pub id: u64,
    pub name: String,
    pub state: RunState,
    pub started_at: String,
    pub completed_at: String,
    pub url: String,
    pub steps: Vec<Step>,
}

/// The jobs of a run's latest attempt.
pub fn run_jobs(token: &str, remote: &Remote, run: u64) -> anyhow::Result<Vec<Job>> {
    let v = api(token, "GET", &format!("repos/{}/actions/runs/{run}/jobs?per_page=100", remote.slug()), None)?;
    Ok(parse_jobs(&v))
}

pub fn parse_jobs(v: &Value) -> Vec<Job> {
    let state = |v: &Value| RunState::of(v["status"].as_str().unwrap_or(""), v["conclusion"].as_str().unwrap_or(""));
    let text = |v: &Value, key: &str| v[key].as_str().unwrap_or("").to_string();
    v["jobs"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|j| Job {
            id: j["id"].as_u64().unwrap_or(0),
            name: text(j, "name"),
            state: state(j),
            started_at: text(j, "started_at"),
            completed_at: text(j, "completed_at"),
            url: text(j, "html_url"),
            steps: j["steps"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|s| Step {
                    name: text(s, "name"),
                    state: state(s),
                    started_at: text(s, "started_at"),
                    completed_at: text(s, "completed_at"),
                })
                .collect(),
        })
        .collect()
}

/// Run the whole workflow again, or (`failed_only`) just the jobs that failed.
pub fn rerun(token: &str, remote: &Remote, run: u64, failed_only: bool) -> anyhow::Result<()> {
    let what = if failed_only { "rerun-failed-jobs" } else { "rerun" };
    api(token, "POST", &format!("repos/{}/actions/runs/{run}/{what}", remote.slug()), None)?;
    Ok(())
}

pub fn cancel_run(token: &str, remote: &Remote, run: u64) -> anyhow::Result<()> {
    api(token, "POST", &format!("repos/{}/actions/runs/{run}/cancel", remote.slug()), None)?;
    Ok(())
}

/// The part of a finished job's log worth reading (see [`log_excerpt`]).
pub fn job_log(token: &str, remote: &Remote, job: u64) -> anyhow::Result<Vec<String>> {
    let path = format!("repos/{}/actions/jobs/{job}/logs", remote.slug());
    // Logs are full of colour codes, which gh won't print without being told it may.
    let raw = match run_gh(Some(token), &["api", "--allow-escape-sequences", &path], None) {
        Err(err) if format!("{err}").contains("unknown flag") => run_gh(Some(token), &["api", &path], None)?,
        other => other?,
    };
    Ok(log_excerpt(&raw))
}

/// The most lines of a log shown.
const LOG_LINES: usize = 400;

/// A job's log made readable: no timestamps or colour codes, the runner's markers turned into
/// plain text. When something failed, it's the step that failed, up to its error; otherwise the
/// end of the log.
pub fn log_excerpt(raw: &str) -> Vec<String> {
    let lines: Vec<String> = raw
        .lines()
        .map(|line| {
            // Each line starts with an RFC 3339 time and a space (the first after a BOM).
            let line = line.trim_start_matches('\u{feff}');
            let line = match line.split_once(' ') {
                Some((at, rest)) if at.len() >= 20 && at.ends_with('Z') && at.as_bytes()[4] == b'-' => rest,
                _ => line,
            };
            strip_ansi(line)
        })
        .filter(|line| line != "##[endgroup]")
        .map(|line| {
            if let Some(rest) = line.strip_prefix("##[group]") {
                format!("▸ {rest}")
            } else if let Some(rest) = line.strip_prefix("##[error]") {
                format!("Error: {rest}")
            } else if let Some(rest) = line.strip_prefix("##[warning]") {
                format!("Warning: {rest}")
            } else if let Some(rest) = line.strip_prefix("##[command]") {
                format!("$ {rest}")
            } else {
                line
            }
        })
        .collect();
    let (start, end) = match lines.iter().position(|l| l.starts_with("Error: ")) {
        Some(error) => {
            let step = lines[..error].iter().rposition(|l| l.starts_with("▸ Run ")).unwrap_or(0);
            (step, error + 1)
        }
        None => (0, lines.len()),
    };
    let start = start.max(end.saturating_sub(LOG_LINES));
    lines[start..end].to_vec()
}

/// Text without its terminal escape sequences.
pub fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\u{1b}' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            // CSI: parameters, then a final byte from @ to ~.
            Some('[') => {
                for ch in chars.by_ref() {
                    if ('@'..='~').contains(&ch) {
                        break;
                    }
                }
            }
            // OSC: up to BEL or ESC \.
            Some(']') => {
                while let Some(ch) = chars.next() {
                    if ch == '\u{7}' || (ch == '\u{1b}' && chars.next_if_eq(&'\\').is_some()) {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// "45s", "1m 52s", "2h 3m": how long from `start` to `end` (or to `now` while it's going).
pub fn duration(start: &str, end: &str, now: chrono::DateTime<chrono::Utc>) -> String {
    let Ok(from) = chrono::DateTime::parse_from_rfc3339(start) else { return String::new() };
    let to = chrono::DateTime::parse_from_rfc3339(end).map(|t| t.with_timezone(&chrono::Utc)).unwrap_or(now);
    let secs = (to - from.with_timezone(&chrono::Utc)).num_seconds().max(0);
    match secs {
        0..60 => format!("{secs}s"),
        60..3_600 => format!("{}m {}s", secs / 60, secs % 60),
        _ => format!("{}h {}m", secs / 3_600, secs % 3_600 / 60),
    }
}

// ---------- small helpers for the view ----------

/// "3m", "5h", "2d", "Nov 3": how long ago an ISO-8601 time was.
pub fn ago(iso: &str, now: chrono::DateTime<chrono::Utc>) -> String {
    let Ok(at) = chrono::DateTime::parse_from_rfc3339(iso) else { return String::new() };
    let secs = (now - at.with_timezone(&chrono::Utc)).num_seconds().max(0);
    match secs {
        0..60 => "now".into(),
        60..3_600 => format!("{}m", secs / 60),
        3_600..86_400 => format!("{}h", secs / 3_600),
        86_400..2_592_000 => format!("{}d", secs / 86_400),
        _ => at.format("%b %-d").to_string(),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn publication_pushes_only_the_reviewed_commit_and_rejects_stale_head() {
        let project = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let root = project.path();
        git(bare.path(), None, &["init", "--bare"]).unwrap();
        let run = |args: &[&str]| git(root, None, args).unwrap();
        run(&["init", "-b", "main"]);
        run(&["config", "core.hooksPath", "/dev/null"]);
        run(&["config", "commit.gpgSign", "false"]);
        run(&["config", "user.name", "Test"]);
        run(&["config", "user.email", "test@example.com"]);
        run(&["remote", "add", "origin", bare.path().to_str().unwrap()]);
        run(&["commit", "--allow-empty", "-m", "reviewed"]);
        let dest = Destination {
            remote: Remote {
                name: "origin".into(),
                host: "github.com".into(),
                owner: "example".into(),
                repo: "test".into(),
            },
            base: "main".into(),
            login: "user".into(),
            head: crate::delivery::Head::read(root).unwrap(),
        };
        assert!(dest.publish(root, "main", "title", "").is_err());
        dest.push_reviewed(root, "topic", None).unwrap();
        dest.push_reviewed(root, "topic", None).unwrap();
        run(&["commit", "--allow-empty", "-m", "later"]);
        assert!(dest.push_reviewed(root, "topic", None).is_err());
        assert_eq!(
            git(bare.path(), None, &["show-ref"]).unwrap().trim(),
            format!("{} refs/heads/topic", dest.head.sha)
        );
    }

    #[test]
    fn the_merge_button_starts_on_the_last_method_the_repository_still_allows() {
        use super::{MergeMethod, RepoInfo};
        let all = RepoInfo { allow_squash: true, allow_merge: true, allow_rebase: true, ..Default::default() };
        assert_eq!(MergeMethod::initial(None, &all), MergeMethod::Squash, "nothing picked yet: the first allowed");
        assert_eq!(MergeMethod::initial(Some(MergeMethod::Merge), &all), MergeMethod::Merge);
        let no_merge = RepoInfo { allow_merge: false, ..all };
        assert_eq!(MergeMethod::initial(Some(MergeMethod::Merge), &no_merge), MergeMethod::Squash);
        let rebase_only = RepoInfo { allow_rebase: true, ..Default::default() };
        assert_eq!(MergeMethod::initial(Some(MergeMethod::Merge), &rebase_only), MergeMethod::Rebase);
        assert_eq!(serde_json::to_string(&MergeMethod::Merge).unwrap(), "\"merge\"");
    }

    #[test]
    fn last_patch_line_is_the_end_of_the_last_file() {
        let patch = "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1,2 +1,2 @@\n a\n-b\n+c\n\
diff --git a/y.rs b/y.rs\n--- a/y.rs\n+++ b/y.rs\n@@ -10,3 +12,4 @@ fn f()\n ctx\n+new\n ctx\n ctx\n";
        assert_eq!(super::last_patch_line(patch), Some((false, 15)));
        let deleted_last =
            "diff --git a/z b/z\n--- a/z\n+++ b/z\n@@ -4,2 +4,1 @@\n keep\n-gone\n\\ No newline at end of file\n";
        assert_eq!(super::last_patch_line(deleted_last), Some((true, 5)));
        let binary = "diff --git a/x b/x\n@@ -1 +1 @@\n-a\n+b\ndiff --git a/i.png b/i.png\nBinary files differ\n";
        assert_eq!(super::last_patch_line(binary), None);
    }

    use super::*;

    fn remote(host: &str, owner: &str) -> Remote {
        Remote { name: "origin".into(), host: host.into(), owner: owner.into(), repo: "r".into() }
    }

    #[test]
    fn remote_urls_of_every_shape_are_read() {
        let cases = [
            ("git@github_personal:turbineBMW/TJ.git", ("github_personal", "turbineBMW", "TJ")),
            (
                "github_fieldhook:Liftwerx-Solutions-Inc/FieldHook.git",
                ("github_fieldhook", "Liftwerx-Solutions-Inc", "FieldHook"),
            ),
            ("https://github.com/owner/repo", ("github.com", "owner", "repo")),
            ("https://user@github.com/owner/repo.git/", ("github.com", "owner", "repo")),
            ("ssh://git@github.com:22/owner/repo.git", ("github.com", "owner", "repo")),
        ];
        for (url, (host, owner, repo)) in cases {
            assert_eq!(parse_remote_url(url), Some((host.into(), owner.into(), repo.into())), "{url}");
        }
        assert_eq!(parse_remote_url("/local/path/repo"), None);
        assert_eq!(parse_remote_url("https://github.com/only-owner"), None);
    }

    #[test]
    fn the_account_follows_the_owner_then_the_ssh_alias() {
        let accounts = vec!["fieldhook".to_string(), "turbineBMW".to_string()];
        assert_eq!(guess_account(&accounts, &remote("github_personal", "turbinebmw")).as_deref(), Some("turbineBMW"));
        assert_eq!(
            guess_account(&accounts, &remote("github_fieldhook", "Liftwerx-Solutions-Inc")).as_deref(),
            Some("fieldhook")
        );
        assert_eq!(guess_account(&accounts, &remote("github.com", "someone-else")), None);
    }

    #[test]
    fn accounts_list_the_active_one_first() {
        let json = r#"{"hosts":{"github.com":[
            {"state":"success","active":false,"login":"b"},
            {"state":"success","active":true,"login":"a"},
            {"state":"error","active":false,"login":"broken"}]}}"#;
        assert_eq!(parse_accounts(json).unwrap(), vec!["a", "b"]);
    }

    #[test]
    fn pull_requests_read_state_checks_and_reviews() {
        let v: Value = serde_json::from_str(
            r#"{"number":7,"title":"Add it","author":{"login":"me"},"headRefName":"feat","baseRefName":"main",
            "isDraft":true,"state":"OPEN","isCrossRepository":false,"reviewDecision":"APPROVED",
            "statusCheckRollup":[
              {"__typename":"CheckRun","name":"ci","status":"COMPLETED","conclusion":"SUCCESS"},
              {"__typename":"CheckRun","name":"lint","status":"IN_PROGRESS","conclusion":""},
              {"__typename":"StatusContext","context":"deploy","state":"SUCCESS"}],
            "additions":5,"deletions":2,"changedFiles":1,"comments":[{},{}],"labels":[{"name":"bug"}],
            "updatedAt":"2026-11-25T10:00:00Z","url":"u"}"#,
        )
        .unwrap();
        let pr = parse_pull_request(&v);
        assert_eq!(pr.state, PrState::Draft);
        assert_eq!(pr.checks_state(), ChecksState::Pending);
        assert_eq!(pr.checks[1].status, "In progress");
        assert_eq!(pr.comments, 2);
        assert_eq!(pr.labels, vec!["bug"]);
        let merged: Value = serde_json::from_str(r#"{"state":"MERGED","isDraft":true}"#).unwrap();
        assert_eq!(parse_pull_request(&merged).state, PrState::Merged);
    }

    #[test]
    fn a_failing_check_wins_the_roll_up() {
        let check = |state| Check { name: "c".into(), state, status: String::new(), url: None };
        assert_eq!(roll_up(&[]), ChecksState::None);
        assert_eq!(roll_up(&[check(ChecksState::Passing), check(ChecksState::Pending)]), ChecksState::Pending);
        assert_eq!(roll_up(&[check(ChecksState::Pending), check(ChecksState::Failing)]), ChecksState::Failing);
    }

    #[test]
    fn checks_run_until_none_is_pending_or_the_pull_request_is_done() {
        let check = |state| Check { name: "c".into(), state, status: String::new(), url: None };
        let v: Value = serde_json::from_str(r#"{"state":"OPEN"}"#).unwrap();
        let mut pr = parse_pull_request(&v);
        assert!(!pr.checks_running());
        pr.checks = vec![check(ChecksState::Failing), check(ChecksState::Pending)];
        assert!(pr.checks_running());
        pr.state = PrState::Draft;
        assert!(pr.checks_running());
        pr.state = PrState::Merged;
        assert!(!pr.checks_running());
        pr.state = PrState::Open;
        pr.checks = vec![check(ChecksState::Failing), check(ChecksState::Passing)];
        assert!(!pr.checks_running());
    }

    #[test]
    fn the_timeline_mixes_comments_and_reviews_in_order() {
        let v: Value = serde_json::from_str(
            r#"{"comments":[{"author":{"login":"a"},"body":"second","createdAt":"2026-01-02T00:00:00Z"}],
            "reviews":[
              {"author":{"login":"b"},"body":"","state":"APPROVED","submittedAt":"2026-01-03T00:00:00Z"},
              {"author":{"login":"c"},"body":"first","state":"COMMENTED","submittedAt":"2026-01-01T00:00:00Z"},
              {"author":{"login":"d"},"body":"","state":"COMMENTED","submittedAt":"2026-01-04T00:00:00Z"}],
            "commits":[{"oid":"abc","messageHeadline":"Do it","authors":[{"login":"","name":"Someone"}],"committedDate":"x"}]}"#,
        )
        .unwrap();
        let detail = parse_detail(&v, &Value::Null, String::new());
        let order: Vec<&str> = detail.timeline.iter().map(|t| t.author.as_str()).collect();
        assert_eq!(order, vec!["c", "a", "b"], "a bare COMMENTED review only has line comments");
        assert_eq!(detail.commits[0].author, "Someone");
    }

    #[test]
    fn review_threads_say_which_line_comments_are_resolved() {
        let page: Value = serde_json::from_str(
            r#"{"nodes":[
              {"id":"PRRT_a","isResolved":true,"comments":{"nodes":[{"databaseId":5}]}},
              {"id":"PRRT_b","isResolved":false,"comments":{"nodes":[{"databaseId":9}]}},
              {"id":"PRRT_c","isResolved":false,"comments":{"nodes":[]}}]}"#,
        )
        .unwrap();
        let comments: Value = serde_json::from_str(
            r#"[{"id":5,"path":"a.rs","line":1,"body":"one"},{"id":6,"path":"a.rs","line":1,"body":"re","in_reply_to_id":5},
               {"id":9,"path":"b.rs","line":2,"body":"two"},{"id":12,"path":"c.rs","line":3,"body":"three"}]"#,
        )
        .unwrap();
        let mut detail = parse_detail(&Value::Null, &comments, String::new());
        detail.review_threads = parse_review_threads(&page);
        assert_eq!(detail.review_threads.len(), 2, "a thread with no comment is left out");
        assert!(detail.is_resolved(5) && !detail.is_resolved(9) && !detail.is_resolved(12));
        assert_eq!(detail.threads().len(), 3);
        let open: Vec<u64> = detail.unresolved_threads().iter().map(|t| t[0].id).collect();
        assert_eq!(open, vec![9, 12], "a thread GitHub didn't mention counts as open");
    }

    #[test]
    fn a_review_sends_line_comments_and_ranges() {
        let drafts = vec![
            DraftComment { path: "a.rs".into(), side: "RIGHT".into(), start_line: 3, line: 3, body: "one".into() },
            DraftComment { path: "b.rs".into(), side: "LEFT".into(), start_line: 1, line: 4, body: "range".into() },
        ];
        let body = review_body(ReviewEvent::RequestChanges, "", "sha", &drafts);
        assert_eq!(body["event"], "REQUEST_CHANGES");
        assert!(body.get("body").is_none());
        assert_eq!(body["commit_id"], "sha");
        assert!(body["comments"][0].get("start_line").is_none());
        assert_eq!(body["comments"][1]["start_line"], 1);
        assert_eq!(body["comments"][1]["start_side"], "LEFT");
    }

    #[test]
    fn status_reads_branch_tracking_and_dirt() {
        let text = "# branch.oid abc\n# branch.head feat\n# branch.upstream origin/feat\n# branch.ab +2 -5\n1 .M N... 100644 100644 100644 a b src/x.rs\n? new.txt\n";
        let s = parse_status(text);
        assert_eq!(s.branch.as_deref(), Some("feat"));
        assert_eq!(s.upstream.as_deref(), Some("origin/feat"));
        assert_eq!((s.ahead, s.behind, s.dirty), (2, 5, 2));
        assert_eq!(parse_status("# branch.head (detached)\n").branch, None);
    }

    #[test]
    fn branches_list_remote_ones_once() {
        let text = "refs/heads/main\x00100\x00m\nrefs/remotes/origin/main\x00100\x00m\nrefs/remotes/origin/HEAD\x00100\x00m\nrefs/remotes/origin/feat\x00200\x00f\nrefs/remotes/upstream/x\x00300\x00x\n";
        let list = parse_branches(text, "origin");
        assert_eq!(
            list.iter().map(|b| (b.name.as_str(), b.remote_only)).collect::<Vec<_>>(),
            vec![("feat", true), ("main", false)]
        );
    }

    #[test]
    fn a_branch_is_on_its_open_pull_request_or_the_merged_one_it_is_still_at() {
        let pr = |number: u64, state: &str, sha: &str, fork: bool| {
            parse_pull_request(&serde_json::json!({
                "number": number, "state": state, "headRefOid": sha, "headRefName": "feat", "isCrossRepository": fork
            }))
        };
        let pick = |prs: &[&PullRequest], sha: &str| {
            super::pick_branch_pull_request(prs.iter().map(|p| (*p).clone()).collect(), sha).map(|p| p.number)
        };
        let (fork, merged, open) = (pr(9, "OPEN", "a", true), pr(8, "MERGED", "a", false), pr(7, "OPEN", "b", false));
        assert_eq!(pick(&[&fork, &merged, &open], "a"), Some(7), "the open one wins; a fork's isn't ours");
        assert_eq!(pick(&[&fork, &merged], "a"), Some(8));
        assert_eq!(pick(&[&fork, &merged], "c"), None, "new commits since the merge start over");
        assert_eq!(pick(&[&merged], ""), None);
    }

    #[test]
    fn times_read_as_ago() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-11-25T12:00:00Z").unwrap().with_timezone(&chrono::Utc);
        assert_eq!(ago("2026-11-25T11:58:00Z", now), "2m");
        assert_eq!(ago("2026-11-25T07:00:00Z", now), "5h");
        assert_eq!(ago("2026-11-22T12:00:00Z", now), "3d");
        assert_eq!(ago("2026-01-03T12:00:00Z", now), "Jan 3");
        assert_eq!(ago("garbage", now), "");
    }

    #[test]
    fn workflow_runs_read_their_state_and_who_started_them() {
        let v: Value = serde_json::from_str(
            r#"{"total_count":2,"workflow_runs":[
              {"id":46,"name":"CI","display_title":"Merge pull request #59","run_number":126,"run_attempt":2,
               "event":"push","status":"completed","conclusion":"success","head_branch":"main","head_sha":"52a9ed0",
               "created_at":"2026-11-27T16:20:00Z","run_started_at":"2026-11-27T16:26:21Z",
               "updated_at":"2026-11-27T16:28:15Z","html_url":"u",
               "actor":{"login":"bot"},"triggering_actor":{"login":"me"}},
              {"id":47,"name":"CI","status":"queued","conclusion":null,"actor":{"login":"bot"},
               "created_at":"2026-11-27T17:00:00Z"}]}"#,
        )
        .unwrap();
        let runs = parse_runs(&v);
        assert_eq!(runs.len(), 2);
        assert_eq!((runs[0].number, runs[0].attempt, runs[0].state), (126, 2, RunState::Passed));
        assert_eq!(runs[0].actor, "me", "who re-ran it, not who first pushed");
        assert_eq!(runs[0].started_at, "2026-11-27T16:26:21Z");
        assert_eq!((runs[1].state, runs[1].actor.as_str()), (RunState::Queued, "bot"));
        assert_eq!(runs[1].started_at, "2026-11-27T17:00:00Z", "not started yet: when it was made");
        assert!(runs[1].state.active() && !runs[0].state.active());
    }

    #[test]
    fn run_states_follow_status_then_conclusion() {
        assert_eq!(RunState::of("in_progress", ""), RunState::Running);
        assert_eq!(RunState::of("waiting", ""), RunState::Queued);
        assert_eq!(RunState::of("completed", "neutral"), RunState::Passed);
        assert_eq!(RunState::of("completed", "cancelled"), RunState::Cancelled);
        assert_eq!(RunState::of("completed", "skipped"), RunState::Skipped);
        assert_eq!(RunState::of("completed", "timed_out"), RunState::Failed);
        assert_eq!(RunState::of("completed", "startup_failure"), RunState::Failed);
    }

    #[test]
    fn jobs_read_with_their_steps() {
        let v: Value = serde_json::from_str(
            r#"{"jobs":[{"id":9,"name":"build","status":"completed","conclusion":"failure",
              "started_at":"2026-11-27T12:00:00Z","completed_at":"2026-11-27T12:01:52Z","html_url":"j",
              "steps":[{"name":"Format","status":"completed","conclusion":"failure","number":6,
                        "started_at":"2026-11-27T12:01:50Z","completed_at":"2026-11-27T12:01:51Z"},
                       {"name":"Test","status":"completed","conclusion":"skipped","number":7}]}]}"#,
        )
        .unwrap();
        let jobs = parse_jobs(&v);
        assert_eq!((jobs[0].id, jobs[0].state), (9, RunState::Failed));
        let steps: Vec<_> = jobs[0].steps.iter().map(|s| (s.name.as_str(), s.state)).collect();
        assert_eq!(steps, vec![("Format", RunState::Failed), ("Test", RunState::Skipped)]);
    }

    #[test]
    fn a_failed_log_shows_the_failing_step_up_to_its_error() {
        let raw = "\u{feff}2026-11-27T12:00:49.2271745Z ##[group]Runner Image\n\
2026-11-27T12:00:49.2271745Z image line\n\
2026-11-27T12:00:49.2271745Z ##[endgroup]\n\
2026-11-27T12:01:00.0000000Z ##[group]Run cargo build\n\
2026-11-27T12:01:00.0000000Z built\n\
2026-11-27T12:01:52.2890683Z ##[group]Run cargo fmt --check\n\
2026-11-27T12:01:52.2890967Z \u{1b}[36;1mcargo fmt --check\u{1b}[0m\n\
2026-11-27T12:01:52.2891801Z ##[endgroup]\n\
2026-11-27T12:01:53.2272824Z Diff in src/x.rs:490:\n\
2026-11-27T12:01:53.4057207Z ##[error]Process completed with exit code 1.\n\
2026-11-27T12:01:53.4406862Z Post job cleanup.\n\
2026-11-27T12:01:53.5000000Z ##[command]/usr/bin/git config --unset x\n";
        assert_eq!(
            log_excerpt(raw),
            vec![
                "▸ Run cargo fmt --check",
                "cargo fmt --check",
                "Diff in src/x.rs:490:",
                "Error: Process completed with exit code 1.",
            ]
        );
        let passed = "2026-11-27T12:00:00.0Z ##[group]Run x\n2026-11-27T12:00:01.0Z ##[command]x --go\n2026-11-27T12:00:02.0Z ok\n";
        assert_eq!(log_excerpt(passed), vec!["▸ Run x", "$ x --go", "ok"], "nothing failed: the whole (short) log");
        let long: String = (0..1000).map(|i| format!("2026-11-27T12:00:00.0Z line {i}\n")).collect();
        let tail = log_excerpt(&long);
        assert_eq!((tail.len(), tail[0].as_str()), (LOG_LINES, "line 600"), "a long log keeps its end");
    }

    #[test]
    fn escape_sequences_are_stripped() {
        assert_eq!(strip_ansi("\u{1b}[1m\u{1b}[31merror\u{1b}[0m: x"), "error: x");
        assert_eq!(strip_ansi("\u{1b}]8;;http://x\u{7}link\u{1b}]8;;\u{1b}\\ done"), "link done");
    }

    #[test]
    fn durations_read_short() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-11-25T12:00:00Z").unwrap().with_timezone(&chrono::Utc);
        assert_eq!(duration("2026-11-25T11:59:15Z", "2026-11-25T11:59:59Z", now), "44s");
        assert_eq!(duration("2026-11-25T11:58:00Z", "2026-11-25T11:59:52Z", now), "1m 52s");
        assert_eq!(duration("2026-11-25T09:57:00Z", "", now), "2h 3m", "still going: up to now");
        assert_eq!(duration("", "", now), "");
    }

    fn stacked_base() -> PullRequest {
        parse_pull_request(&json!({ "number": 5, "headRefName": "feat/a&b#1", "baseRefName": "main" }))
    }

    #[test]
    fn pull_requests_built_on_a_merged_branch_move_before_it_is_deleted() {
        let mut calls = Vec::new();
        let merged = delete_merged_branch("o/r", &stacked_base(), |method, path, body| {
            calls
                .push(format!("{method} {path} {}", body.map(Value::to_string).unwrap_or_default()).trim().to_string());
            Ok(if method == "GET" { json!([{ "number": 6 }, { "number": 7 }]) } else { Value::Null })
        });
        assert_eq!(
            calls,
            [
                "GET repos/o/r/pulls?state=open&base=feat/a%26b%231&per_page=100",
                "PATCH repos/o/r/pulls/6 {\"base\":\"main\"}",
                "PATCH repos/o/r/pulls/7 {\"base\":\"main\"}",
                "DELETE repos/o/r/git/refs/heads/feat/a%26b%231",
            ]
        );
        let tidied = Ok("Switched to main.".to_string());
        assert_eq!(
            merged.message(&stacked_base(), Some(&tidied)),
            (true, "Merged #5. Moved #6, #7 to main. Switched to main.".into())
        );
    }

    #[test]
    fn a_branch_stays_when_a_pull_request_built_on_it_cannot_move() {
        for failing in ["GET", "PATCH"] {
            let merged = delete_merged_branch("o/r", &stacked_base(), |method, _, _| {
                assert_ne!(method, "DELETE", "the branch must stay");
                anyhow::ensure!(method != failing, "HTTP 422");
                Ok(json!([{ "number": 6 }]))
            });
            let (ok, text) = merged.message(&stacked_base(), None);
            assert!(!ok);
            assert!(text.starts_with("Merged #5, but kept the branch because "), "{text}");
            assert!(text.ends_with("HTTP 422."), "{text}");
        }
    }

    #[test]
    fn merging_says_what_it_does_to_pull_requests_built_on_the_branch() {
        let mut detail = parse_detail(&json!({ "number": 5, "baseRefName": "main" }), &json!([]), String::new());
        assert_eq!(detail.stacked_note(MergeMethod::Squash, true), None);
        detail.stacked = vec![6];
        assert_eq!(
            detail.stacked_note(MergeMethod::Squash, true).unwrap(),
            "#6 is built on this branch. Squashing rewrites these commits, so it may show them again or conflict. A merge commit avoids this."
        );
        assert!(!detail.stacked_note(MergeMethod::Rebase, false).unwrap().contains("merge commit"));
        assert!(!detail.stacked_note(MergeMethod::Merge, true).unwrap().contains("conflict"));
    }

    /// Reads a real repository through gh: `TJ_LIVE_REPO=~/Projects/X cargo test -- --ignored live_github`
    #[test]
    #[ignore]
    fn live_github_picks_an_account_and_reads_pull_requests() {
        let root = PathBuf::from(std::env::var("TJ_LIVE_REPO").expect("set TJ_LIVE_REPO to a clone"));
        let remote = super::remote(&root).unwrap().expect("a GitHub remote");
        let accounts = accounts().unwrap();
        let (login, token, info) = pick_account(&accounts, &remote).unwrap();
        let prs = pull_requests(&token, &remote, PrFilter::Merged).unwrap();
        eprintln!("{} -> {login} (push: {}, {} merged PRs)", remote.slug(), info.can_push, prs.len());
        if let Some(pr) = prs.first() {
            let detail = pull_request(&token, &remote, pr.number).unwrap();
            eprintln!("#{}: {} commits, {} bytes of patch", pr.number, detail.commits.len(), detail.patch.len());
            assert!(!detail.patch.is_empty());
            let resolved = detail.review_threads.iter().filter(|t| t.resolved).count();
            let behind = behind_by(&token, &remote, &pr.base, &detail.head_sha).unwrap();
            eprintln!(
                "{} threads ({} known to GitHub, {resolved} resolved); head is {behind} behind {}",
                detail.threads().len(),
                detail.review_threads.len(),
                pr.base
            );
        }
        let status = local_status(&root).unwrap();
        eprintln!("branch {:?}, ahead {}, behind {}", status.branch, status.ahead, status.behind);
        let failed = workflow_runs(&token, &remote, RunFilter::Failed).unwrap();
        eprintln!("{} failed runs", failed.len());
        if let Some(run) = failed.first() {
            let jobs = run_jobs(&token, &remote, run.id).unwrap();
            let job = jobs.iter().find(|j| j.state == RunState::Failed).expect("a failed job");
            let log = job_log(&token, &remote, job.id).unwrap();
            eprintln!("run #{} job {}: {} log lines, ending {:?}", run.number, job.name, log.len(), log.last());
            assert!(log.last().is_some_and(|l| l.starts_with("Error: ")));
        }
    }

    /// Checking out and pulling against a real (local) remote.
    #[test]
    fn checkout_and_pull_follow_the_remote() {
        let base = std::env::temp_dir().join(format!("tj-gh-{}", crate::store::new_id()));
        let (origin, clone) = (base.join("origin.git"), base.join("clone"));
        std::fs::create_dir_all(&base).unwrap();
        let sh = |dir: &Path, args: &[&str]| {
            let out = Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        sh(&base, &["init", "-q", "--bare", "-b", "main", origin.to_str().unwrap()]);
        sh(&base, &["clone", "-q", origin.to_str().unwrap(), clone.to_str().unwrap()]);
        for args in [
            &["config", "user.email", "t@example.com"][..],
            &["config", "user.name", "T"],
            &["config", "commit.gpgsign", "false"],
        ] {
            sh(&clone, args);
        }
        sh(&clone, &["commit", "-q", "--allow-empty", "-m", "one"]);
        sh(&clone, &["push", "-q", "-u", "origin", "main"]);
        sh(&clone, &["switch", "-q", "-c", "feat"]);
        sh(&clone, &["commit", "-q", "--allow-empty", "-m", "feature"]);
        sh(&clone, &["push", "-q", "origin", "feat"]);
        sh(&clone, &["switch", "-q", "main"]);
        sh(&clone, &["branch", "-q", "-D", "feat"]);

        let pr = PullRequest {
            number: 1,
            title: "t".into(),
            author: "a".into(),
            head: "feat".into(),
            head_sha: String::new(),
            base: "main".into(),
            state: PrState::Open,
            cross_repo: false,
            review_decision: String::new(),
            checks: vec![],
            additions: 0,
            deletions: 0,
            changed_files: 0,
            comments: 0,
            labels: vec![],
            updated_at: String::new(),
            url: String::new(),
        };
        assert_eq!(checkout(&clone, None, "origin", &pr).unwrap(), "feat");
        let status = local_status(&clone).unwrap();
        assert_eq!(status.branch.as_deref(), Some("feat"));
        assert_eq!(status.upstream.as_deref(), Some("origin/feat"));

        // Someone else pushes to main; switching back and pulling brings it in.
        sh(&clone, &["switch", "-q", "main"]);
        sh(&clone, &["commit", "-q", "--allow-empty", "-m", "two"]);
        sh(&clone, &["push", "-q", "origin", "main"]);
        sh(&clone, &["reset", "-q", "--hard", "HEAD~1"]);
        fetch(&clone, None, "origin").unwrap();
        assert_eq!(local_status(&clone).unwrap().behind, 1);
        pull(&clone, None).unwrap();
        assert_eq!(local_status(&clone).unwrap().behind, 0);

        let list = branches(&clone, "origin").unwrap();
        assert!(list.iter().any(|b| b.name == "feat" && !b.remote_only));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// After a squash merge on GitHub: back onto main, main pulled, the merged branch gone; but a
    /// branch with work the pull request didn't have, or a dirty tree, is left alone.
    #[test]
    fn tidying_after_a_merge_pulls_the_base_and_drops_only_merged_branches() {
        let base = std::env::temp_dir().join(format!("tj-gh-{}", crate::store::new_id()));
        let (origin, clone, other) = (base.join("origin.git"), base.join("clone"), base.join("other"));
        std::fs::create_dir_all(&base).unwrap();
        let sh = |dir: &Path, args: &[&str]| -> String {
            let out = Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        sh(&base, &["init", "-q", "--bare", "-b", "main", origin.to_str().unwrap()]);
        for dir in [&clone, &other] {
            sh(&base, &["clone", "-q", origin.to_str().unwrap(), dir.to_str().unwrap()]);
            for args in [
                &["config", "user.email", "t@example.com"][..],
                &["config", "user.name", "T"],
                &["config", "commit.gpgsign", "false"],
            ] {
                sh(dir, args);
            }
        }
        sh(&clone, &["commit", "-q", "--allow-empty", "-m", "one"]);
        sh(&clone, &["push", "-q", "-u", "origin", "main"]);
        sh(&other, &["pull", "-q", "origin", "main"]);
        let pr = |number: u64, head: &str| PullRequest {
            number,
            title: "t".into(),
            author: "a".into(),
            head: head.into(),
            head_sha: String::new(),
            base: "main".into(),
            state: PrState::Open,
            cross_repo: false,
            review_decision: String::new(),
            checks: vec![],
            additions: 0,
            deletions: 0,
            changed_files: 0,
            comments: 0,
            labels: vec![],
            updated_at: String::new(),
            url: String::new(),
        };
        // GitHub squash-merges `feat`: a new commit on main, and the branch deleted.
        let squash = |head: &str| {
            sh(&other, &["commit", "-q", "--allow-empty", "-m", &format!("squashed {head}")]);
            sh(&other, &["push", "-q", "origin", "main", &format!(":{head}")]);
        };

        sh(&clone, &["switch", "-q", "-c", "feat"]);
        sh(&clone, &["commit", "-q", "--allow-empty", "-m", "feature"]);
        sh(&clone, &["push", "-q", "-u", "origin", "feat"]);
        let head = sh(&clone, &["rev-parse", "HEAD"]);
        squash("feat");
        fetch(&clone, None, "origin").unwrap();
        let said = tidy_after_merge(&clone, "origin", &pr(1, "feat"), &head, true).unwrap();
        assert_eq!(said, "Switched to main, main is up to date, deleted feat.");
        let status = local_status(&clone).unwrap();
        assert_eq!((status.branch.as_deref(), status.behind), (Some("main"), 0));
        assert!(sh(&clone, &["branch", "--list", "feat"]).is_empty());

        // A commit made after the pull request's head keeps the branch.
        sh(&clone, &["switch", "-q", "-c", "more"]);
        sh(&clone, &["commit", "-q", "--allow-empty", "-m", "pushed"]);
        sh(&clone, &["push", "-q", "-u", "origin", "more"]);
        let head = sh(&clone, &["rev-parse", "HEAD"]);
        sh(&clone, &["commit", "-q", "--allow-empty", "-m", "not pushed"]);
        squash("more");
        fetch(&clone, None, "origin").unwrap();
        let said = tidy_after_merge(&clone, "origin", &pr(2, "more"), &head, true).unwrap();
        assert!(said.ends_with("kept more: it has commits the pull request didn't."), "{said}");
        assert_eq!(sh(&clone, &["branch", "--list", "more"]), "more");

        // Uncommitted changes on the branch: nothing moves.
        sh(&clone, &["switch", "-q", "-c", "dirty"]);
        std::fs::write(clone.join("wip.txt"), "wip").unwrap();
        let err = tidy_after_merge(&clone, "origin", &pr(3, "dirty"), "", true).unwrap_err();
        assert!(err.to_string().contains("uncommitted"), "{err}");
        assert_eq!(local_status(&clone).unwrap().branch.as_deref(), Some("dirty"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn comment_markdown_preserves_soft_breaks_like_github() {
        // The 80/20 block from a pull request description: single newlines between lines become
        // hard breaks, with both LF and CRLF endings.
        let body =
            "## 80/20\n\n✅ Merging: **one `StoredFileViewer`**.\n🧪 Tested: **14 tests**.\n⚠️ Risk: **shared code**.";
        assert_eq!(
            comment_markdown(body),
            "## 80/20\n\n✅ Merging: **one `StoredFileViewer`**.  \n🧪 Tested: **14 tests**.  \n⚠️ Risk: **shared code**."
        );
        assert_eq!(comment_markdown("line 1\r\nline 2\r\nline 3"), "line 1  \r\nline 2  \r\nline 3");

        // Inline spans on adjacent lines, or spanning lines.
        assert_eq!(comment_markdown("**a**\n**b**"), "**a**  \n**b**");
        assert_eq!(comment_markdown("`a`\n`b`"), "`a`  \n`b`");
        assert_eq!(comment_markdown("**first\nsecond**"), "**first  \nsecond**");

        // Blockquotes and wrapped list items preserve their inner line breaks without breaking
        // list item boundaries.
        assert_eq!(comment_markdown("> first\n> second"), "> first  \n> second");
        assert_eq!(comment_markdown("- first\n  continued\n- second"), "- first  \n  continued\n- second");

        // Existing hard breaks aren't doubled; code blocks, inline code, tables, HTML blocks and
        // math blocks stay untouched.
        assert_eq!(comment_markdown("a  \nb"), "a  \nb");
        assert_eq!(comment_markdown("a\\\nb"), "a\\\nb");
        assert_eq!(comment_markdown("```rust\nlet a = 1;\nlet b = 2;\n```"), "```rust\nlet a = 1;\nlet b = 2;\n```");
        assert_eq!(comment_markdown("See `a\nb` here."), "See `a\nb` here.");
        assert_eq!(comment_markdown("| A | B |\n| - | - |\n| 1 | 2 |"), "| A | B |\n| - | - |\n| 1 | 2 |");
        assert_eq!(
            comment_markdown("<details>\n<summary>More</summary>\n\nline 1\nline 2\n</details>"),
            "<details>\n<summary>More</summary>\n\nline 1  \nline 2\n</details>"
        );
        assert_eq!(comment_markdown("$$\nx = 1\ny = 2\n$$"), "$$\nx = 1\ny = 2\n$$");
    }

    #[gpui_kit::test]
    fn comment_markdown_renders_each_80_20_item_on_its_own_line(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::AppContext as _;
        let body =
            "## 80/20\n\n✅ Merging: **one `StoredFileViewer`**.\n🧪 Tested: **14 tests**.\n⚠️ Risk: **shared code**.";
        let state = cx.new(|cx| gpui_kit::component::text::TextViewState::markdown(&comment_markdown(body), cx));
        cx.run_until_parked();
        let rendered = state.read_with(cx, |s, _| s.rendered_text().as_str().to_string());
        assert!(
            rendered.contains("✅ Merging: one StoredFileViewer.\n🧪 Tested: 14 tests.\n⚠️ Risk: shared code."),
            "expected each 80/20 item on its own line, got:\n{rendered:?}"
        );
    }

    #[test]
    fn resolve_gh_binary_bypasses_mise_shims() {
        let temp = tempfile::tempdir().unwrap();
        let shims = temp.path().join("mise/shims");
        let real_mise = temp.path().join("mise/installs/gh/bin");
        let system = temp.path().join("usr/bin");
        std::fs::create_dir_all(&shims).unwrap();
        std::fs::create_dir_all(&real_mise).unwrap();
        std::fs::create_dir_all(&system).unwrap();
        std::fs::write(shims.join("gh"), "#!/bin/sh\n").unwrap();
        std::fs::write(real_mise.join("gh"), "#!/bin/sh\n").unwrap();
        std::fs::write(system.join("gh"), "#!/bin/sh\n").unwrap();

        // When mise/shims comes first, resolve through `mise which gh` once to the real binary.
        let resolved = resolve_gh_binary(vec![shims.clone(), system.clone()], || Some(real_mise.join("gh")));
        assert_eq!(resolved, real_mise.join("gh"));

        // If `mise which gh` fails, skip the shim and fall through to the system binary.
        let fallback = resolve_gh_binary(vec![shims.clone(), system.clone()], || None);
        assert_eq!(fallback, system.join("gh"));

        // If a non-shim directory comes first, don't call mise at all.
        let mut called = false;
        let direct = resolve_gh_binary(vec![system.clone(), shims], || {
            called = true;
            None
        });
        assert_eq!(direct, system.join("gh"));
        assert!(!called);
    }

    #[test]
    fn parse_check_status_reads_checks_and_mergeability() {
        let v = json!({
            "state": "OPEN",
            "isDraft": false,
            "reviewDecision": "APPROVED",
            "mergeable": "MERGEABLE",
            "mergeStateStatus": "CLEAN",
            "headRefOid": "abc1234",
            "statusCheckRollup": [
                { "name": "ci", "status": "COMPLETED", "conclusion": "SUCCESS", "detailsUrl": "https://example.com/1" },
                { "name": "lint", "status": "IN_PROGRESS", "conclusion": "" }
            ]
        });
        let status = parse_check_status(&v);
        assert_eq!(status.state, PrState::Open);
        assert_eq!(status.review_decision, "APPROVED");
        assert_eq!(status.mergeable, "MERGEABLE");
        assert_eq!(status.merge_state, "CLEAN");
        assert_eq!(status.head_sha, "abc1234");
        assert_eq!(status.checks.len(), 2);
        assert_eq!(status.checks[0].state, ChecksState::Passing);
        assert_eq!(status.checks[1].state, ChecksState::Pending);
    }
}
