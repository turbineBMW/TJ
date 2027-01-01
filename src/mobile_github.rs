//! The phone's GitHub page: pull requests, reviews, merges, Actions and the local branch. These
//! make the same `github` calls as the desktop's GitHub tab, off the UI thread, since git and
//! GitHub can block on disk, credentials or the network.

use crate::github::{self, ChecksState, MergeMethod, PrFilter, PrState, ReviewEvent, RunFilter, RunState};
use crate::store::Project;
use crate::tracked::{Fresh, TrackedPr};
use anyhow::{Context as _, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

/// Phone operations that only read, so they need no epoch or command ID.
const READS: &[&str] = &["gh", "pulls", "pull", "checks", "runs", "jobs", "log", "tracked_refresh"];
const WRITES: &[&str] = &[
    "gh_account",
    "pr_comment",
    "pr_review",
    "pr_reply",
    "pr_resolve",
    "pr_merge",
    "pr_update_branch",
    "pr_ready",
    "pr_open",
    "pr_checkout",
    "git_fetch",
    "git_pull",
    "git_push",
    "git_switch",
    "run_rerun",
    "run_cancel",
    "fix",
];

/// Whether this module answers `op`, off the UI thread.
pub fn handles(op: &str) -> bool {
    READS.contains(&op) || WRITES.contains(&op)
}

pub fn is_read(op: &str) -> bool {
    READS.contains(&op)
}

/// What the background part of a request came to.
pub enum Done {
    /// The reply.
    Data(Value),
    /// A prompt to send to an agent, on the UI thread.
    Send(String),
    /// Fresh states for tracked pull requests, to save on the UI thread.
    Tracked(Vec<(String, Result<Option<Fresh>>)>),
}

/// The project's GitHub remote, with the account to use for it.
#[derive(Clone)]
struct Repo {
    remote: github::Remote,
    login: String,
    token: String,
    info: Option<github::RepoInfo>,
}

/// How long an account and its token are used again. Finding them takes several programs and
/// requests to GitHub, and a phone's page makes a few calls at once.
const ACCOUNT_TIME: Duration = Duration::from_secs(300);
type Known = (github::Remote, Option<String>);
static ACCOUNTS: Mutex<Vec<(Known, Instant, Repo)>> = Mutex::new(Vec::new());

fn connect(project: &Project) -> Result<Repo> {
    let remote = github::remote(&project.path)?.context("No GitHub remote")?;
    let known = (remote.clone(), project.github_account.clone());
    let mut accounts = ACCOUNTS.lock().unwrap();
    accounts.retain(|(_, found, _)| found.elapsed() < ACCOUNT_TIME);
    if let Some((_, _, repo)) = accounts.iter().find(|(k, _, _)| *k == known) {
        return Ok(repo.clone());
    }
    drop(accounts);
    let repo = find_account(project, remote)?;
    ACCOUNTS.lock().unwrap().push((known, Instant::now(), repo.clone()));
    Ok(repo)
}

/// After a failure the token may be out of date, so the next call looks it up again.
fn forget(repo: &Repo) {
    ACCOUNTS.lock().unwrap().retain(|(_, _, r)| r.token != repo.token);
}

fn find_account(project: &Project, remote: github::Remote) -> Result<Repo> {
    ensure!(github::gh_installed(), "The GitHub CLI (gh) isn't installed on the computer");
    match &project.github_account {
        Some(login) => Ok(Repo { token: github::token(login)?, login: login.clone(), remote, info: None }),
        None => {
            let (login, token, info) = github::pick_account(&github::accounts()?, &remote)?;
            Ok(Repo { remote, login, token, info: Some(info) })
        }
    }
}

fn number(b: &Value) -> Result<u64> {
    b["number"].as_u64().context("Missing pull request number")
}

fn text(b: &Value) -> &str {
    b["text"].as_str().unwrap_or_default()
}

fn local_branch(project: &Project) -> Option<String> {
    github::local_status(&project.path).ok().and_then(|s| s.branch)
}

/// Run the background part of a request. `tracked` holds the tracked pull requests to read for
/// `tracked_refresh`.
pub fn run(project: &Project, tracked: Vec<TrackedPr>, b: &Value) -> Result<Done> {
    let op = b["op"].as_str().unwrap_or_default();
    if op == "tracked_refresh" {
        return Ok(Done::Tracked(crate::tracked::fetch_all(tracked)));
    }
    let repo = connect(project)?;
    let done = call(project, &repo, op, b);
    if done.is_err() {
        forget(&repo);
    }
    done
}

fn call(project: &Project, repo: &Repo, op: &str, b: &Value) -> Result<Done> {
    let (token, remote, root) = (repo.token.as_str(), &repo.remote, project.path.as_path());
    let said = |text: String| Ok(Done::Data(json!({ "message": text })));
    match op {
        "gh" | "gh_account" => Ok(Done::Data(repository(project, repo)?)),
        "pulls" => {
            let filter = match b["filter"].as_str() {
                Some("merged") => PrFilter::Merged,
                Some("closed") => PrFilter::Closed,
                _ => PrFilter::Open,
            };
            let prs = github::pull_requests(token, remote, filter)?;
            Ok(Done::Data(json!({ "prs": prs.iter().map(pr_json).collect::<Vec<_>>() })))
        }
        "pull" => {
            let detail = github::pull_request(token, remote, number(b)?)?;
            // Only the note on pull requests built on this one needs the repository's settings.
            let merge_allowed = !detail.stacked.is_empty()
                && match &repo.info {
                    Some(info) => info.allow_merge,
                    None => github::repo_info(token, remote).is_ok_and(|info| info.allow_merge),
                };
            Ok(Done::Data(detail_json(&detail, &repo.login, merge_allowed, local_branch(project).as_deref())))
        }
        "checks" => Ok(Done::Data(checks_json(&github::pull_request_checks(token, remote, number(b)?)?))),
        "runs" => {
            let filter = match b["filter"].as_str() {
                Some("running") => RunFilter::Running,
                Some("failed") => RunFilter::Failed,
                _ => RunFilter::All,
            };
            let runs = github::workflow_runs(token, remote, filter)?;
            Ok(Done::Data(json!({ "runs": runs.iter().map(run_json).collect::<Vec<_>>() })))
        }
        "jobs" => {
            let jobs = github::run_jobs(token, remote, b["run"].as_u64().context("Missing run")?)?;
            Ok(Done::Data(json!({ "jobs": jobs.iter().map(job_json).collect::<Vec<_>>() })))
        }
        "log" => {
            let lines = github::job_log(token, remote, b["job"].as_u64().context("Missing job")?)?;
            Ok(Done::Data(json!({ "lines": lines })))
        }
        "pr_comment" => {
            github::comment(token, remote, number(b)?, text(b))?;
            said("Comment posted.".into())
        }
        "pr_review" => {
            let number = number(b)?;
            let event = match b["event"].as_str() {
                Some("approve") => ReviewEvent::Approve,
                Some("request_changes") => ReviewEvent::RequestChanges,
                Some("comment") => ReviewEvent::Comment,
                _ => bail!("Unknown review"),
            };
            let drafts = drafts(&b["drafts"])?;
            let sha = b["sha"].as_str().unwrap_or_default();
            github::submit_review(token, remote, number, event, text(b), sha, &drafts)?;
            said(match event {
                ReviewEvent::Approve => format!("Approved #{number}."),
                ReviewEvent::RequestChanges => format!("Requested changes on #{number}."),
                ReviewEvent::Comment => "Review sent.".into(),
            })
        }
        "pr_reply" => {
            github::reply(token, remote, number(b)?, b["to"].as_u64().context("Missing comment")?, text(b))?;
            said("Reply posted.".into())
        }
        "pr_resolve" => {
            let resolved = b["resolved"].as_bool().context("Missing resolved")?;
            github::set_resolved(token, b["thread"].as_str().context("Missing review thread")?, resolved)?;
            said(if resolved { "Conversation resolved." } else { "Conversation reopened." }.into())
        }
        "pr_merge" => {
            let pr = github::pull_request_summary(token, remote, number(b)?)?;
            let method = merge_method(b["method"].as_str())?;
            let sha = b["sha"].as_str().unwrap_or_default();
            let delete = b["delete_branch"].as_bool().unwrap_or(true);
            let merged = github::merge(token, remote, &pr, method, sha, delete)?;
            // Bring the merge in locally, so Pull shows it straight away.
            let fetched = github::fetch(root, Some(token), &remote.name);
            if !b["tidy"].as_bool().unwrap_or(false) {
                return said(merged.message(&pr, None).1);
            }
            // A fork's pr-N branch was made by TJ, so it goes too.
            let drop_branch = (delete && merged.kept.is_none()) || pr.cross_repo;
            let tidied = fetched.and_then(|_| github::tidy_after_merge(root, &remote.name, &pr, sha, drop_branch));
            said(merged.message(&pr, Some(&tidied)).1)
        }
        "pr_update_branch" => {
            let number = number(b)?;
            github::update_branch(token, remote, number, b["sha"].as_str().unwrap_or_default())?;
            said(format!("Updating #{number} with its base branch."))
        }
        "pr_ready" => {
            let number = number(b)?;
            github::set_ready(token, remote, number)?;
            said(format!("#{number} is ready for review."))
        }
        "pr_open" => {
            let (number, open) = (number(b)?, b["open"].as_bool().context("Missing open")?);
            if !text(b).trim().is_empty() {
                github::comment(token, remote, number, text(b))?;
            }
            github::set_open(token, remote, number, open)?;
            said(if open { format!("Reopened #{number}.") } else { format!("Closed #{number}.") })
        }
        "pr_checkout" => {
            let pr = github::pull_request_summary(token, remote, number(b)?)?;
            let branch = github::checkout(root, Some(token), &remote.name, &pr)?;
            said(format!("Checked out {branch}."))
        }
        "git_fetch" => {
            github::fetch(root, Some(token), &remote.name)?;
            said("Fetched.".into())
        }
        "git_pull" => {
            github::fetch(root, Some(token), &remote.name)?;
            let behind = github::local_status(root)?.behind;
            github::pull(root, Some(token))?;
            said(match behind {
                0 => "Already up to date.".into(),
                1 => "Pulled 1 commit.".into(),
                n => format!("Pulled {n} commits."),
            })
        }
        "git_push" => {
            github::push(root, Some(token), &remote.name, &github::local_status(root)?)?;
            said("Pushed.".into())
        }
        "git_switch" => {
            let (name, remote_only) = (b["branch"].as_str().unwrap_or_default(), b["remote_only"].as_bool());
            // Only a branch git listed, so a name can't reach git as one of its options.
            let branch = github::branches(root, &remote.name)?
                .into_iter()
                .find(|br| br.name == name && remote_only.is_none_or(|r| r == br.remote_only))
                .context("No such branch. Reload and pick it again.")?;
            github::switch(root, &remote.name, &branch)?;
            said(format!("Switched to {name}."))
        }
        "run_rerun" => {
            let failed_only = b["failed_only"].as_bool().unwrap_or(false);
            github::rerun(token, remote, b["run"].as_u64().context("Missing run")?, failed_only)?;
            said(if failed_only { "Rerunning the failed jobs." } else { "Rerunning the workflow." }.into())
        }
        "run_cancel" => {
            github::cancel_run(token, remote, b["run"].as_u64().context("Missing run")?)?;
            said("Cancelling the run.".into())
        }
        "fix" => Ok(Done::Send(fix_prompt(project, repo, b)?)),
        _ => bail!("Unsupported operation"),
    }
}

/// The prompt the desktop's Fix and Address buttons write.
fn fix_prompt(project: &Project, repo: &Repo, b: &Value) -> Result<String> {
    use crate::fix_prompt;
    let (token, remote) = (repo.token.as_str(), &repo.remote);
    let branch = local_branch(project);
    let branch = branch.as_deref();
    let failed_jobs = |run: u64, only: Option<u64>| -> Result<String> {
        let workflow = github::workflow_run(token, remote, run)?;
        let jobs = github::run_jobs(token, remote, run)?;
        let picked: Vec<_> = jobs
            .iter()
            .filter(|j| match only {
                Some(id) => j.id == id,
                None => j.state == RunState::Failed,
            })
            .collect();
        ensure!(
            !picked.is_empty(),
            if only.is_some() { "That job isn't in the run" } else { "No failed job to fix in this run." }
        );
        let mut prompts = Vec::new();
        for job in picked {
            let log = github::job_log(token, remote, job.id)?;
            prompts.push(fix_prompt::failed_job(&remote.slug(), &workflow, job, &log, branch).1);
        }
        Ok(prompts.join("\n\n---\n\n"))
    };
    match b["kind"].as_str() {
        Some("job") => {
            failed_jobs(b["run"].as_u64().context("Missing run")?, Some(b["job"].as_u64().context("Missing job")?))
        }
        Some("run") => failed_jobs(b["run"].as_u64().context("Missing run")?, None),
        Some(kind @ ("thread" | "review" | "feedback")) => {
            let detail = github::pull_request(token, remote, number(b)?)?;
            let (_, text) = match kind {
                "thread" => {
                    let root = b["root"].as_u64().context("Missing review thread")?;
                    let threads = detail.threads();
                    let thread = threads.iter().find(|t| t[0].id == root).context("That review thread is gone")?;
                    fix_prompt::review_thread(&detail.pr, thread, branch)
                }
                "review" => {
                    let ix = b["index"].as_u64().context("Missing review")? as usize;
                    let item = detail.timeline.get(ix).context("That review is gone. Reload the pull request.")?;
                    fix_prompt::review(&detail.pr, item, branch)
                }
                _ => fix_prompt::all_feedback(
                    &detail.pr,
                    &detail.timeline,
                    &detail.unresolved_threads(),
                    Some(&repo.login),
                    branch,
                )
                .context("No open review feedback from others on this pull request.")?,
            };
            Ok(text)
        }
        _ => bail!("Unknown fix"),
    }
}

fn merge_method(name: Option<&str>) -> Result<MergeMethod> {
    match name {
        Some("squash") => Ok(MergeMethod::Squash),
        Some("merge") => Ok(MergeMethod::Merge),
        Some("rebase") => Ok(MergeMethod::Rebase),
        _ => bail!("Unknown merge method"),
    }
}

/// The merge method a phone's merge request asks for, to remember for the project.
pub fn requested_merge_method(b: &Value) -> Option<MergeMethod> {
    merge_method(b["method"].as_str()).ok()
}

fn drafts(v: &Value) -> Result<Vec<github::DraftComment>> {
    let mut out = Vec::new();
    for d in v.as_array().into_iter().flatten() {
        let line = d["line"].as_u64().context("Missing line in a line comment")?;
        let side = d["side"].as_str().unwrap_or("RIGHT");
        ensure!(matches!(side, "LEFT" | "RIGHT"), "Unknown side in a line comment");
        let body = d["body"].as_str().unwrap_or_default().trim();
        ensure!(!body.is_empty(), "A line comment is empty");
        out.push(github::DraftComment {
            path: d["path"].as_str().filter(|p| !p.is_empty()).context("Missing path in a line comment")?.into(),
            side: side.into(),
            start_line: d["start_line"].as_u64().unwrap_or(line).min(line),
            line,
            body: body.into(),
        });
    }
    Ok(out)
}

// ---------- replies ----------

fn repository(project: &Project, repo: &Repo) -> Result<Value> {
    // Each waits on a program or on GitHub, so they run side by side. The settings are read
    // again even when they came with the account, which may have been found minutes ago.
    let (info, local, branches, accounts) = std::thread::scope(|s| {
        let info = s.spawn(|| github::repo_info(&repo.token, &repo.remote));
        let local = s.spawn(|| github::local_status(&project.path).unwrap_or_default());
        let branches = s.spawn(|| github::branches(&project.path, &repo.remote.name).unwrap_or_default());
        let accounts = github::accounts().unwrap_or_default();
        (info.join().unwrap(), local.join().unwrap(), branches.join().unwrap(), accounts)
    });
    let info = info?;
    let current = local.branch.clone();
    Ok(json!({
        "repo": repo.remote.slug(),
        "url": repo.remote.web_url(),
        "account": repo.login,
        "accounts": accounts,
        "chosen": project.github_account,
        "info": {
            "default_branch": info.default_branch,
            "description": info.description,
            "private": info.private,
            "can_push": info.can_push,
            "allow_squash": info.allow_squash,
            "allow_merge": info.allow_merge,
            "allow_rebase": info.allow_rebase,
            "delete_branch_on_merge": info.delete_branch_on_merge,
        },
        "local": {
            "branch": local.branch,
            "upstream": local.upstream,
            "ahead": local.ahead,
            "behind": local.behind,
            "dirty": local.dirty,
        },
        "branches": branches.iter().map(|b| json!({
            "name": b.name,
            "remote_only": b.remote_only,
            "current": !b.remote_only && current.as_deref() == Some(b.name.as_str()),
        })).collect::<Vec<_>>(),
        "merge_method": method_name(MergeMethod::initial(project.github_merge_method, &info)),
        "pull_after_merge": project.github_pull_after_merge,
    }))
}

fn method_name(method: MergeMethod) -> &'static str {
    match method {
        MergeMethod::Squash => "squash",
        MergeMethod::Merge => "merge",
        MergeMethod::Rebase => "rebase",
    }
}

fn state_name(state: PrState) -> &'static str {
    match state {
        PrState::Open => "open",
        PrState::Draft => "draft",
        PrState::Merged => "merged",
        PrState::Closed => "closed",
    }
}

fn checks_name(state: ChecksState) -> &'static str {
    match state {
        ChecksState::None => "none",
        ChecksState::Pending => "pending",
        ChecksState::Passing => "passing",
        ChecksState::Failing => "failing",
    }
}

fn check_json(c: &github::Check) -> Value {
    json!({ "name": c.name, "state": checks_name(c.state), "status": c.status, "url": c.url })
}

fn pr_json(pr: &github::PullRequest) -> Value {
    json!({
        "number": pr.number,
        "title": pr.title,
        "author": pr.author,
        "head": pr.head,
        "base": pr.base,
        "state": state_name(pr.state),
        "cross_repo": pr.cross_repo,
        "review_decision": pr.review_decision,
        "checks": pr.checks.iter().map(check_json).collect::<Vec<_>>(),
        "checks_state": checks_name(pr.checks_state()),
        "additions": pr.additions,
        "deletions": pr.deletions,
        "changed_files": pr.changed_files,
        "comments": pr.comments,
        "labels": pr.labels,
        "updated_at": pr.updated_at,
        "url": pr.url,
    })
}

fn checks_json(s: &github::PrCheckStatus) -> Value {
    json!({
        "state": state_name(s.state),
        "checks": s.checks.iter().map(check_json).collect::<Vec<_>>(),
        "checks_state": checks_name(github::roll_up(&s.checks)),
        "review_decision": s.review_decision,
        "mergeable": s.mergeable,
        "merge_state": s.merge_state,
        "head_sha": s.head_sha,
    })
}

fn detail_json(d: &github::PrDetail, me: &str, merge_allowed: bool, local_branch: Option<&str>) -> Value {
    use crate::changes::ChangeKind;
    let files = crate::changes::from_patch(&d.patch).map(|c| c.files).unwrap_or_default();
    let threads = d
        .threads()
        .into_iter()
        .map(|t| {
            let first = &t[0];
            let state = d.thread_state(first.id);
            json!({
                "root": first.id,
                "node": state.map(|s| s.id.clone()),
                "resolved": state.is_some_and(|s| s.resolved),
                "path": first.path,
                "line": first.line,
                "side": first.side,
                "diff_hunk": first.diff_hunk,
                "comments": t.iter().map(|c| json!({
                    "id": c.id, "author": c.author, "body": c.body, "at": c.at, "reply_to": c.reply_to,
                })).collect::<Vec<_>>(),
            })
        })
        .collect::<Vec<_>>();
    json!({
        "pr": pr_json(&d.pr),
        "body": d.body,
        "created_at": d.created_at,
        "mergeable": d.mergeable,
        "merge_state": d.merge_state,
        "head_sha": d.head_sha,
        "behind_by": d.behind_by,
        "stacked_notes": {
            "squash": d.stacked_note(MergeMethod::Squash, merge_allowed),
            "merge": d.stacked_note(MergeMethod::Merge, merge_allowed),
            "rebase": d.stacked_note(MergeMethod::Rebase, merge_allowed),
        },
        "timeline": d.timeline.iter().enumerate().map(|(index, t)| json!({
            "index": index, "author": t.author, "body": t.body, "at": t.at, "review": t.review,
        })).collect::<Vec<_>>(),
        "commits": d.commits.iter().map(|c| json!({
            "sha": c.sha, "headline": c.headline, "author": c.author, "at": c.at,
        })).collect::<Vec<_>>(),
        "threads": threads,
        "files": files.iter().map(|f| json!({
            "path": f.path,
            "kind": match f.kind {
                ChangeKind::Added => "added",
                ChangeKind::Modified => "modified",
                ChangeKind::Deleted => "deleted",
                ChangeKind::Renamed => "renamed",
            },
            "additions": f.additions,
            "deletions": f.deletions,
            "patch": f.patch,
        })).collect::<Vec<_>>(),
        "me": me,
        "local_branch": local_branch,
        "checked_out": local_branch == Some(github::local_branch_for(&d.pr).as_str()),
    })
}

fn run_state_name(state: RunState) -> &'static str {
    match state {
        RunState::Queued => "queued",
        RunState::Running => "running",
        RunState::Passed => "passed",
        RunState::Failed => "failed",
        RunState::Cancelled => "cancelled",
        RunState::Skipped => "skipped",
    }
}

fn run_json(r: &github::WorkflowRun) -> Value {
    json!({
        "id": r.id,
        "number": r.number,
        "attempt": r.attempt,
        "workflow": r.workflow,
        "title": r.title,
        "event": r.event,
        "branch": r.branch,
        "sha": r.sha,
        "actor": r.actor,
        "state": run_state_name(r.state),
        "state_label": r.state.label(),
        "active": r.state.active(),
        "started_at": r.started_at,
        "updated_at": r.updated_at,
        "url": r.url,
    })
}

fn job_json(j: &github::Job) -> Value {
    json!({
        "id": j.id,
        "name": j.name,
        "state": run_state_name(j.state),
        "state_label": j.state.label(),
        "started_at": j.started_at,
        "completed_at": j.completed_at,
        "url": j.url,
        "steps": j.steps.iter().map(|s| json!({
            "name": s.name,
            "state": run_state_name(s.state),
            "state_label": s.state.label(),
            "started_at": s.started_at,
            "completed_at": s.completed_at,
        })).collect::<Vec<_>>(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_and_writes_are_routed_here_and_reads_skip_the_command_check() {
        for op in ["gh", "pulls", "pull", "checks", "runs", "jobs", "log", "tracked_refresh"] {
            assert!(handles(op) && is_read(op), "{op}");
        }
        for op in ["pr_merge", "pr_review", "git_push", "run_cancel", "fix", "gh_account"] {
            assert!(handles(op) && !is_read(op), "{op}");
        }
        for op in ["snapshot", "send", "notebook", "note_add", "diff", "prs", "pr"] {
            assert!(!handles(op), "{op}");
        }
    }

    #[test]
    fn line_comments_from_the_phone_are_checked() {
        let ok = drafts(&json!([{"path":"src/a.rs","side":"LEFT","start_line":9,"line":4,"body":" hi "}])).unwrap();
        assert_eq!(
            ok,
            vec![github::DraftComment {
                path: "src/a.rs".into(),
                side: "LEFT".into(),
                start_line: 4,
                line: 4,
                body: "hi".into()
            }]
        );
        assert!(drafts(&Value::Null).unwrap().is_empty());
        assert!(drafts(&json!([{"path":"a","line":1,"body":" "}])).is_err());
        assert!(drafts(&json!([{"path":"a","side":"UP","line":1,"body":"x"}])).is_err());
        assert!(drafts(&json!([{"line":1,"body":"x"}])).is_err());
    }

    #[test]
    fn merge_methods_round_trip() {
        for method in MergeMethod::ALL {
            assert_eq!(merge_method(Some(method_name(method))).unwrap(), method);
        }
        assert!(merge_method(Some("octopus")).is_err());
        assert_eq!(requested_merge_method(&json!({"method":"rebase"})), Some(MergeMethod::Rebase));
    }

    #[test]
    fn pull_request_detail_names_states_and_finds_the_checked_out_branch() {
        let v = json!({
            "number": 7, "title": "Fix", "author": {"login": "ann"}, "headRefName": "fix", "baseRefName": "main",
            "isDraft": false, "state": "OPEN", "isCrossRepository": false, "reviewDecision": "APPROVED",
            "statusCheckRollup": [{"__typename":"CheckRun","name":"ci","status":"IN_PROGRESS","conclusion":""}],
            "additions": 3, "deletions": 1, "changedFiles": 1, "comments": [], "labels": [],
            "updatedAt": "2026-01-01T00:00:00Z", "url": "https://github.com/o/r/pull/7", "body": "Body",
            "createdAt": "2026-01-01T00:00:00Z", "mergeable": "MERGEABLE", "mergeStateStatus": "CLEAN",
            "reviews": [{"author":{"login":"bob"},"state":"APPROVED","body":"","submittedAt":"2026-01-02T00:00:00Z"}],
            "commits": [], "headRefOid": "abc"
        });
        let patch = "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n";
        let line = json!([{"id": 5, "path": "x", "line": 1, "side": "RIGHT", "user": {"login": "bob"},
            "body": "Why?", "created_at": "2026-01-02T00:00:00Z", "diff_hunk": "@@ -1 +1 @@\n+b"}]);
        let detail = github::parse_detail(&v, &line, patch.into());
        let out = detail_json(&detail, "ann", true, Some("fix"));
        assert_eq!(out["pr"]["state"], "open");
        assert_eq!(out["pr"]["checks_state"], "pending");
        assert_eq!(out["checked_out"], true);
        assert_eq!(out["timeline"][0]["index"], 0);
        assert_eq!(out["timeline"][0]["review"], "APPROVED");
        assert_eq!(out["threads"][0]["root"], 5);
        assert_eq!(out["threads"][0]["node"], Value::Null);
        assert_eq!(out["threads"][0]["comments"][0]["body"], "Why?");
        assert_eq!(out["files"][0]["path"], "x");
        assert_eq!(out["files"][0]["kind"], "modified");
        assert_eq!(detail_json(&detail, "ann", true, Some("main"))["checked_out"], false);
    }

    #[test]
    fn runs_and_jobs_carry_state_names_and_labels() {
        let runs = github::parse_runs(&json!({"workflow_runs":[{"id":1,"run_number":4,"name":"CI",
            "status":"completed","conclusion":"failure","display_title":"t","event":"push","head_branch":"main",
            "head_sha":"s","actor":{"login":"ann"},"created_at":"x","updated_at":"y","html_url":"u"}]}));
        let run = run_json(&runs[0]);
        assert_eq!((run["state"].as_str(), run["state_label"].as_str()), (Some("failed"), Some("Failure")));
        assert_eq!(run["active"], false);
        let jobs = github::parse_jobs(&json!({"jobs":[{"id":2,"name":"test","status":"in_progress",
            "steps":[{"name":"Build","status":"completed","conclusion":"success"}]}]}));
        let job = job_json(&jobs[0]);
        assert_eq!(job["state"], "running");
        assert_eq!(job["steps"][0]["state"], "passed");
    }
}
