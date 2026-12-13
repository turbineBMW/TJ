//! Account identity inspection and fail-closed safety guard.
//!
//! Each Claude account in `accounts.toml` maps to a `CLAUDE_CONFIG_DIR` (`~/.claude` when
//! omitted). Because OAuth logins happen outside TJ (in a browser or terminal), a config
//! directory can silently end up signed into the wrong account — for example, both "Personal"
//! and "Work" pointing at an Enterprise org.
//!
//! Before TJ runs any Claude session, background job, or probe, it inspects the config
//! directories on disk (`.credentials.json` and `.claude.json`) and checks two invariants:
//!
//! 1. **No duplicates:** when multiple Claude accounts are configured, no two may share a
//!    config directory or resolve to the same underlying Claude identity (account + org).
//!    This inspects `.claude.json` even when an account's OAuth token has expired, so an
//!    expired Work login still catches a Personal directory that took over Work's org.
//! 2. **No silent identity drift:** when an account has a pinned expected identity, its
//!    directory must not be signed into a different account or organization.
//!
//! If either invariant fails, TJ blocks all Claude usage until the user fixes or confirms the
//! accounts in Settings -> Accounts. Other AI tools (such as Antigravity) keep working.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use gpui_kit::BorrowAppContext as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::agent::AgentKind;
use crate::store::Accounts;

/// The underlying provider identity of an account (no secrets or tokens).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountIdentity {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_uuid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org_uuid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
}

impl AccountIdentity {
    pub fn is_empty(&self) -> bool {
        self.email.is_none()
            && self.account_uuid.is_none()
            && self.org_uuid.is_none()
            && self.org_name.is_none()
            && self.plan.is_none()
    }

    /// A comparable key identifying the same user + organization pair across config dirs.
    pub fn canonical_key(&self) -> Option<(String, String)> {
        let org = self
            .org_uuid
            .as_deref()
            .or(self.org_name.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("")
            .to_ascii_lowercase();
        if let Some(uuid) = self.account_uuid.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            return Some((uuid.to_ascii_lowercase(), org));
        }
        if let Some(email) = self.email.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            return Some((email.to_ascii_lowercase(), org));
        }
        if !org.is_empty() {
            return Some((String::new(), org));
        }
        None
    }

    /// Whether `self` (detected on disk) is compatible with `expected` (pinned on the account).
    pub fn matches_expected(&self, expected: &AccountIdentity) -> bool {
        if let Some(exp) = expected.account_uuid.as_deref().filter(|s| !s.is_empty()) {
            match self.account_uuid.as_deref().filter(|s| !s.is_empty()) {
                Some(got) if got.eq_ignore_ascii_case(exp) => {}
                _ => return false,
            }
        }
        if let Some(exp) = expected.org_uuid.as_deref().filter(|s| !s.is_empty()) {
            match self.org_uuid.as_deref().filter(|s| !s.is_empty()) {
                Some(got) if got.eq_ignore_ascii_case(exp) => {}
                _ => return false,
            }
        }
        if let Some(exp) = expected.email.as_deref().filter(|s| !s.is_empty()) {
            match self.email.as_deref().filter(|s| !s.is_empty()) {
                Some(got) if got.eq_ignore_ascii_case(exp) => {}
                _ => return false,
            }
        }
        if expected.org_uuid.as_deref().filter(|s| !s.is_empty()).is_none()
            && let Some(exp) = expected.org_name.as_deref().filter(|s| !s.is_empty())
        {
            match self.org_name.as_deref().filter(|s| !s.is_empty()) {
                Some(got) if got.eq_ignore_ascii_case(exp) => {}
                _ => return false,
            }
        }
        true
    }

    /// Short human-readable summary: "alice@example.com · Acme · Enterprise".
    pub fn display_label(&self) -> String {
        let mut parts = Vec::new();
        if let Some(email) = self.email.as_deref().filter(|s| !s.is_empty()) {
            parts.push(email.to_string());
        }
        if let Some(org) = self.org_name.as_deref().filter(|s| !s.is_empty()) {
            parts.push(org.to_string());
        }
        if let Some(plan) = self.plan.as_deref().map(format_plan).filter(|s| !s.is_empty()) {
            parts.push(plan);
        }
        if parts.is_empty() {
            if let Some(uuid) = self.account_uuid.as_deref().filter(|s| !s.is_empty()) {
                let short: String = uuid.chars().take(8).collect();
                return format!("account {short}");
            }
            if let Some(org) = self.org_uuid.as_deref().filter(|s| !s.is_empty()) {
                let short: String = org.chars().take(8).collect();
                return format!("org {short}");
            }
            return "unknown login".into();
        }
        parts.join(" · ")
    }
}

pub fn format_plan(plan: &str) -> String {
    match plan.to_ascii_lowercase().as_str() {
        "max" => "Max".into(),
        "pro" => "Pro".into(),
        "team" => "Team".into(),
        "enterprise" => "Enterprise".into(),
        other => other.to_string(),
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LoginState {
    LoggedIn,
    Expired,
    #[default]
    LoggedOut,
}

/// What TJ observed on disk for one configured Claude account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountStatus {
    pub id: String,
    pub name: String,
    pub resolved_dir: PathBuf,
    pub login: LoginState,
    pub detected: Option<AccountIdentity>,
    pub expected: Option<AccountIdentity>,
    /// Specific problems found for this account (duplicates or identity drift).
    pub issues: Vec<AccountIssue>,
}

impl AccountStatus {
    pub fn has_duplicate(&self) -> bool {
        self.issues.iter().any(|i| matches!(i, AccountIssue::DuplicateLogin { .. } | AccountIssue::DuplicateDir { .. }))
    }

    pub fn has_mismatch(&self) -> bool {
        self.issues.iter().any(|i| matches!(i, AccountIssue::IdentityMismatch { .. }))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AccountIssue {
    /// Two accounts point at the same config directory on disk.
    DuplicateDir { other_name: String },
    /// Two accounts resolve to the same underlying Claude login.
    DuplicateLogin { other_name: String, identity: String },
    /// The directory is signed into a different account than the pinned expected identity.
    IdentityMismatch { expected: String, actual: String },
}

impl AccountIssue {
    pub fn summary(&self) -> String {
        match self {
            Self::DuplicateDir { other_name } => format!("Uses the same config folder as “{other_name}”."),
            Self::DuplicateLogin { other_name, identity } => {
                format!("Same login as “{other_name}” ({identity}).")
            }
            Self::IdentityMismatch { expected, actual } => {
                format!("Expected {expected}, but signed in as {actual}.")
            }
        }
    }
}

/// The result of auditing every configured Claude account.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AccountAudit {
    pub statuses: Vec<AccountStatus>,
    /// Non-empty when Claude usage must be blocked.
    pub block_reason: Option<String>,
}

impl AccountAudit {
    pub fn is_blocked(&self) -> bool {
        self.block_reason.is_some()
    }

    pub fn status(&self, account_id: &str) -> Option<&AccountStatus> {
        self.statuses.iter().find(|s| s.id == account_id)
    }
}

/// Global live guard kept up to date by the workspace so threads, status cards, and helpers
/// can inspect block state and re-verify on disk right before executing a Claude command.
#[derive(Clone, Debug, Default)]
pub struct AccountGuard {
    pub claude: AccountAudit,
    /// Snapshot needed for synchronous fail-closed re-checks right before spawning Claude.
    pub accounts: Option<Accounts>,
    pub home: Option<PathBuf>,
}

impl gpui_kit::Global for AccountGuard {}

impl AccountGuard {
    /// Evaluate every configured Claude account against disk right now.
    pub fn check_now(&self) -> AccountAudit {
        match (&self.accounts, &self.home) {
            (Some(accounts), Some(home)) => audit_claude_accounts(accounts, home),
            _ => self.claude.clone(),
        }
    }

    /// The current block reason for `agent`, checking live on disk when configured.
    pub fn block_reason_for(&self, agent: AgentKind) -> Option<String> {
        match agent {
            AgentKind::Claude => self.check_now().block_reason,
            _ => None,
        }
    }
}

/// Check whether `agent` is currently blocked (using the global [`AccountGuard`]).
pub fn blocked_reason(cx: &gpui_kit::App, agent: AgentKind) -> Option<String> {
    cx.try_global::<AccountGuard>().and_then(|g| g.block_reason_for(agent))
}

/// Re-evaluate `agent` against disk and update the cached [`AccountGuard`] global if its state
/// changed, returning the block reason when blocked.
pub fn sync_blocked_reason(cx: &mut gpui_kit::App, agent: AgentKind) -> Option<String> {
    if agent != AgentKind::Claude || !cx.has_global::<AccountGuard>() {
        return None;
    }
    let audit = cx.global::<AccountGuard>().check_now();
    let reason = audit.block_reason.clone();
    if cx.global::<AccountGuard>().claude != audit {
        cx.update_global::<AccountGuard, _>(|g, _| g.claude = audit);
    }
    reason
}

/// Cached block reason for UI rendering without hitting disk every frame.
pub fn cached_block_reason(cx: &gpui_kit::App, agent: AgentKind) -> Option<String> {
    match agent {
        AgentKind::Claude => cx.try_global::<AccountGuard>().and_then(|g| g.claude.block_reason.clone()),
        _ => None,
    }
}

/// Inspect all configured Claude accounts and decide whether Claude usage must be blocked.
pub fn audit_claude_accounts(accounts: &Accounts, home: &Path) -> AccountAudit {
    let mut statuses: Vec<AccountStatus> = accounts
        .accounts
        .iter()
        .map(|account| {
            let config = claude_home(account.config_path(home).as_deref(), home);
            let resolved_dir = config.clone().unwrap_or_else(|| home.join(".claude"));
            let (login, detected) = inspect_claude_dir(config.as_deref(), home);
            AccountStatus {
                id: account.id.clone(),
                name: account.name.clone(),
                resolved_dir,
                login,
                detected,
                expected: account.expected.clone(),
                issues: Vec::new(),
            }
        })
        .collect();

    let mut block_reasons: Vec<String> = Vec::new();

    // 1. Duplicate config directories (only possible with multiple accounts).
    if statuses.len() > 1 {
        let mut by_dir: HashMap<PathBuf, Vec<usize>> = HashMap::new();
        for (ix, status) in statuses.iter().enumerate() {
            let key = canonical_dir(&status.resolved_dir);
            by_dir.entry(key).or_default().push(ix);
        }
        let mut dir_groups: Vec<Vec<usize>> = by_dir.into_values().filter(|g| g.len() > 1).collect();
        dir_groups.sort_by_key(|g| g[0]);
        for group in dir_groups {
            let names: Vec<String> = group.iter().map(|&i| statuses[i].name.clone()).collect();
            block_reasons.push(format!("{} point to the same Claude config directory.", join_quoted(&names)));
            for &ix in &group {
                for &other in &group {
                    if other != ix {
                        let other_name = statuses[other].name.clone();
                        statuses[ix].issues.push(AccountIssue::DuplicateDir { other_name });
                    }
                }
            }
        }

        // 2. Duplicate underlying Claude login across multiple accounts.
        let mut by_identity: HashMap<(String, String), Vec<usize>> = HashMap::new();
        for (ix, status) in statuses.iter().enumerate() {
            if let Some(key) = status.detected.as_ref().and_then(AccountIdentity::canonical_key) {
                by_identity.entry(key).or_default().push(ix);
            }
        }
        let mut id_groups: Vec<Vec<usize>> = by_identity.into_values().filter(|g| g.len() > 1).collect();
        id_groups.sort_by_key(|g| g[0]);
        for group in id_groups {
            let names: Vec<String> = group.iter().map(|&i| statuses[i].name.clone()).collect();
            let identity = group
                .iter()
                .find_map(|&i| statuses[i].detected.as_ref().map(AccountIdentity::display_label))
                .unwrap_or_else(|| "the same account".into());
            block_reasons.push(format!("{} are both using the same Claude account ({identity}).", join_quoted(&names)));
            for &ix in &group {
                for &other in &group {
                    if other != ix {
                        let other_name = statuses[other].name.clone();
                        statuses[ix]
                            .issues
                            .push(AccountIssue::DuplicateLogin { other_name, identity: identity.clone() });
                    }
                }
            }
        }
    }

    // 3. Pinned identity mismatch (even for a single account).
    for status in &mut statuses {
        let Some(expected) = &status.expected else { continue };
        let Some(detected) = &status.detected else { continue };
        if !detected.matches_expected(expected) {
            let exp = expected.display_label();
            let act = detected.display_label();
            block_reasons.push(format!("“{}” expects {exp}, but is signed in as {act}.", status.name));
            status.issues.push(AccountIssue::IdentityMismatch { expected: exp, actual: act });
        }
    }

    let block_reason = (!block_reasons.is_empty()).then(|| {
        format!(
            "Claude usage is paused to prevent using the wrong account: {} Open Settings → Accounts to fix this.",
            block_reasons.join(" ")
        )
    });

    AccountAudit { statuses, block_reason }
}

/// Pin currently signed-in identities onto accounts that don't have one yet, ONLY when the
/// current audit is completely clean (no duplicates or mismatches). Returns `true` if any
/// account was updated.
pub fn auto_pin_clean_identities(accounts: &mut Accounts, home: &Path) -> bool {
    let audit = audit_claude_accounts(accounts, home);
    if audit.is_blocked() {
        return false;
    }
    let mut changed = false;
    for (account, status) in accounts.accounts.iter_mut().zip(audit.statuses.iter()) {
        if account.expected.is_none()
            && status.login == LoginState::LoggedIn
            && let Some(detected) = &status.detected
            && detected.canonical_key().is_some()
        {
            account.expected = Some(detected.clone());
            changed = true;
        }
    }
    changed
}

/// Omarchy moves the seated login into ~/.claude and parks Main in .primary.
/// Keep logical paths in saved threads and resolve them at each launch, independent
/// of which account is active in the desktop launcher.
pub(crate) fn claude_home(config: Option<&Path>, home: &Path) -> Option<PathBuf> {
    let state = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute() && home == crate::store::home_dir())
        .unwrap_or_else(|| home.join(".local/state"));
    let root = state.join("omarchy/agents/accounts");
    let original = config.map(Path::to_path_buf);
    let Some(registry) = read_json(&root.join("claude.json")) else { return original };
    let Some(seated) = registry["seated"].as_str().filter(|id| !id.is_empty()) else { return original };
    let Some(accounts) = registry["accounts"].as_array() else { return original };
    let Some(row) = accounts.iter().find(|a| a["id"] == seated) else { return original };
    if row["primary"] == true {
        return original;
    }
    let Some(parked) = row["home"].as_str().map(Path::new).filter(|p| p.is_absolute()) else { return original };
    if config.is_none() || config == Some(home.join(".claude").as_path()) {
        Some(root.join("claude/.primary"))
    } else if config == Some(parked) {
        None
    } else {
        original
    }
}

fn canonical_dir(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Read Claude's auth status and account identity directly from its config files (no tokens kept).
pub fn inspect_claude_dir(config_dir: Option<&Path>, home: &Path) -> (LoginState, Option<AccountIdentity>) {
    let dir = config_dir.map(Path::to_path_buf).unwrap_or_else(|| home.join(".claude"));
    let creds_path = dir.join(".credentials.json");
    let config_candidates: Vec<PathBuf> = match config_dir {
        Some(_) => vec![dir.join(".claude.json")],
        // Default Claude config keeps `.claude.json` directly in `$HOME`, with a fallback inside `~/.claude`.
        None => vec![home.join(".claude.json"), dir.join(".claude.json")],
    };

    let creds = read_json(&creds_path);
    let oauth_creds = creds.as_ref().and_then(|v| v.get("claudeAiOauth"));

    let login = match oauth_creds {
        Some(oauth) => {
            let has_token = oauth.get("accessToken").and_then(Value::as_str).is_some_and(|s| !s.is_empty());
            let ended = oauth.get("loginEnded").is_some_and(|v| !v.is_null());
            let expires_at = oauth.get("expiresAt").and_then(Value::as_i64).unwrap_or(0);
            if has_token && !ended && expires_at > 0 { LoginState::LoggedIn } else { LoginState::Expired }
        }
        None => LoginState::LoggedOut,
    };

    let mut cred_id = AccountIdentity::default();
    if let Some(oauth) = oauth_creds {
        cred_id.account_uuid = json_str(oauth, "accountUuid");
        cred_id.org_uuid = json_str(oauth, "organizationUuid");
        cred_id.plan = json_str(oauth, "subscriptionType");
    }

    let config_id = config_candidates.iter().find_map(|path| {
        let v = read_json(path)?;
        let oauth = v.get("oauthAccount")?;
        if oauth.is_null() {
            return None;
        }
        let id = AccountIdentity {
            email: json_str(oauth, "emailAddress"),
            account_uuid: json_str(oauth, "accountUuid"),
            org_uuid: json_str(oauth, "organizationUuid"),
            org_name: json_str(oauth, "organizationName"),
            plan: json_str(oauth, "organizationType").and_then(|t| plan_from_org_type(&t)),
        };
        (!id.is_empty()).then_some(id)
    });

    // Prefer live credentials for UUIDs and plan; enrich with email & org name from `.claude.json`
    // only when `.claude.json` agrees with the live credentials (or live credentials lack UUIDs).
    let merged = match (cred_id.is_empty(), config_id) {
        (true, None) => None,
        (true, Some(cfg)) => Some(cfg),
        (false, None) => Some(cred_id),
        (false, Some(cfg)) => {
            let compatible = cred_id
                .account_uuid
                .as_deref()
                .is_none_or(|a| cfg.account_uuid.as_deref().is_none_or(|b| a.eq_ignore_ascii_case(b)))
                && cred_id
                    .org_uuid
                    .as_deref()
                    .is_none_or(|a| cfg.org_uuid.as_deref().is_none_or(|b| a.eq_ignore_ascii_case(b)));
            if compatible {
                Some(AccountIdentity {
                    email: cfg.email,
                    account_uuid: cred_id.account_uuid.or(cfg.account_uuid),
                    org_uuid: cred_id.org_uuid.or(cfg.org_uuid),
                    org_name: cfg.org_name,
                    plan: cred_id.plan.or(cfg.plan),
                })
            } else {
                Some(cred_id)
            }
        }
    };

    (login, merged)
}

fn read_json(path: &Path) -> Option<Value> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

fn json_str(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
}

fn plan_from_org_type(org_type: &str) -> Option<String> {
    match org_type {
        "claude_enterprise" => Some("enterprise".into()),
        "claude_team" => Some("team".into()),
        "claude_max" => Some("max".into()),
        "claude_pro" => Some("pro".into()),
        other => other.strip_prefix("claude_").map(str::to_string),
    }
}

fn join_quoted(names: &[String]) -> String {
    let quoted: Vec<String> = names.iter().map(|n| format!("“{n}”")).collect();
    match quoted.as_slice() {
        [] => String::new(),
        [one] => one.clone(),
        [a, b] => format!("{a} and {b}"),
        [head @ .., last] => format!("{}, and {last}", head.join(", ")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Account, new_id};

    fn temp_home(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tj-accounts-{name}-{}", new_id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn omarchy_seating_follows_logins_not_the_active_launcher() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let root = home.join(".local/state/omarchy/agents/accounts");
        fs::create_dir_all(&root).unwrap();
        let work = root.join("claude/work");
        let other = home.join(".claude-custom");
        for seated in ["work", "main"] {
            fs::write(
                root.join("claude.json"),
                serde_json::json!({
                    "active":"work", "seated":seated,
                    "accounts":[{"id":"main","primary":true},{"id":"work","home":work}]
                })
                .to_string(),
            )
            .unwrap();
            assert_eq!(claude_home(None, home), (seated == "work").then(|| root.join("claude/.primary")));
            assert_eq!(claude_home(Some(&work), home), (seated == "main").then(|| work.clone()));
            assert_eq!(claude_home(Some(&other), home), Some(other.clone()));
        }
    }

    fn write_claude_login(home: &Path, config_dir: Option<&str>, id: &AccountIdentity, logged_in: bool) {
        let dir = match config_dir {
            Some(d) => crate::store::expand_tilde(d, home),
            None => home.join(".claude"),
        };
        fs::create_dir_all(&dir).unwrap();
        let config_file = match config_dir {
            Some(_) => dir.join(".claude.json"),
            None => home.join(".claude.json"),
        };
        let plan = id.plan.as_deref().unwrap_or("pro");
        let org_type = format!("claude_{plan}");
        fs::write(
            &config_file,
            serde_json::json!({
                "oauthAccount": {
                    "emailAddress": id.email,
                    "accountUuid": id.account_uuid,
                    "organizationUuid": id.org_uuid,
                    "organizationName": id.org_name,
                    "organizationType": org_type,
                }
            })
            .to_string(),
        )
        .unwrap();
        let creds = if logged_in {
            serde_json::json!({
                "claudeAiOauth": {
                    "accessToken": "tok-test",
                    "expiresAt": 1999999999000_i64,
                    "accountUuid": id.account_uuid,
                    "organizationUuid": id.org_uuid,
                    "subscriptionType": plan,
                }
            })
        } else {
            serde_json::json!({
                "claudeAiOauth": {
                    "accessToken": "tok-old",
                    "expiresAt": 0,
                    "loginEnded": "time_limit",
                    "subscriptionType": plan,
                }
            })
        };
        fs::write(dir.join(".credentials.json"), creds.to_string()).unwrap();
    }

    fn test_id(email: &str, account_uuid: &str, org_uuid: &str, org_name: &str, plan: &str) -> AccountIdentity {
        AccountIdentity {
            email: Some(email.into()),
            account_uuid: Some(account_uuid.into()),
            org_uuid: Some(org_uuid.into()),
            org_name: Some(org_name.into()),
            plan: Some(plan.into()),
        }
    }

    #[test]
    fn duplicate_login_blocks_even_when_second_account_expired() {
        let home = temp_home("dup-expired");
        let corp = test_id("user@corp.com", "acc-1", "org-corp", "Corp", "enterprise");
        write_claude_login(&home, None, &corp, true);
        write_claude_login(&home, Some("~/.claude-work"), &corp, false);

        let accounts = Accounts {
            default: "personal".into(),
            accounts: vec![
                Account { id: "personal".into(), name: "Personal".into(), config_dir: None, expected: None },
                Account {
                    id: "work".into(),
                    name: "Work".into(),
                    config_dir: Some("~/.claude-work".into()),
                    expected: None,
                },
            ],
        };

        let audit = audit_claude_accounts(&accounts, &home);
        assert!(audit.is_blocked(), "duplicate enterprise login across Personal and Work must block");
        let reason = audit.block_reason.as_deref().unwrap();
        assert!(reason.contains("Personal") && reason.contains("Work"), "{reason}");
        assert!(reason.contains("user@corp.com"), "{reason}");
        assert!(audit.status("personal").unwrap().has_duplicate());
        assert!(audit.status("work").unwrap().has_duplicate());
        assert_eq!(audit.status("personal").unwrap().login, LoginState::LoggedIn);
        assert_eq!(audit.status("work").unwrap().login, LoginState::Expired);
    }

    #[test]
    fn distinct_accounts_pass_and_auto_pin_catches_later_drift() {
        let home = temp_home("distinct");
        let personal = test_id("me@personal.test", "acc-p", "org-p", "Personal", "max");
        let corp = test_id("me@corp.test", "acc-w", "org-w", "Corp", "enterprise");
        write_claude_login(&home, None, &personal, true);
        write_claude_login(&home, Some("~/.claude-work"), &corp, true);

        let mut accounts = Accounts {
            default: "personal".into(),
            accounts: vec![
                Account { id: "personal".into(), name: "Personal".into(), config_dir: None, expected: None },
                Account {
                    id: "work".into(),
                    name: "Work".into(),
                    config_dir: Some("~/.claude-work".into()),
                    expected: None,
                },
            ],
        };

        assert!(!audit_claude_accounts(&accounts, &home).is_blocked());
        assert!(auto_pin_clean_identities(&mut accounts, &home), "clean distinct accounts get pinned");
        assert!(!auto_pin_clean_identities(&mut accounts, &home), "pinning is idempotent");
        assert_eq!(
            accounts.get("personal").unwrap().expected.as_ref().unwrap().email.as_deref(),
            Some("me@personal.test")
        );

        // Now Personal is accidentally logged into Enterprise, even after Work's directory is gone.
        fs::remove_dir_all(home.join(".claude-work")).unwrap();
        write_claude_login(&home, None, &corp, true);

        let audit = audit_claude_accounts(&accounts, &home);
        assert!(audit.is_blocked(), "pinned identity drift must block even when Work dir was removed");
        assert!(audit.status("personal").unwrap().has_mismatch());
    }

    #[test]
    fn duplicate_config_dir_blocks() {
        let home = temp_home("dup-dir");
        fs::create_dir_all(home.join(".claude")).unwrap();
        let accounts = Accounts {
            default: "a".into(),
            accounts: vec![
                Account { id: "a".into(), name: "A".into(), config_dir: None, expected: None },
                Account { id: "b".into(), name: "B".into(), config_dir: Some("~/.claude".into()), expected: None },
            ],
        };
        let audit = audit_claude_accounts(&accounts, &home);
        assert!(audit.is_blocked());
        assert!(audit.status("a").unwrap().has_duplicate());
        assert!(audit.status("b").unwrap().has_duplicate());
    }
}
