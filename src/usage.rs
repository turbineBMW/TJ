//! Each account's usage limits, shared by every thread on it: a subscription's 5-hour and weekly
//! windows (and extra-usage spend), or a team or enterprise seat's spending limit. Whichever
//! thread hears from `claude` last updates its account, and the status column shows the
//! account of the thread on show.
//!
//! What was last heard is saved (`usage.json`, beside the state file) with the context window
//! each model reported, so a restarted TJ shows numbers before any thread has run. A window that
//! has reset since is shown empty.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use gpui_kit::{App, Global};
use serde::{Deserialize, Serialize};

use crate::agent::UsageWindow;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AccountUsage {
    #[serde(default)]
    /// The plan, such as `max`, `pro`, `team` or `enterprise`.
    pub plan: Option<String>,
    #[serde(default)]
    pub windows: Vec<UsageWindow>,
    /// Unix seconds when usage was last read from the server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<i64>,
}

impl AccountUsage {
    /// Whether this snapshot is older than `max_age_secs` (or has never been checked).
    /// A non-positive `max_age_secs` disables staleness checks.
    pub fn is_stale(&self, now: i64, max_age_secs: i64) -> bool {
        if max_age_secs <= 0 {
            return false;
        }
        self.updated_at.is_none_or(|at| now.saturating_sub(at) >= max_age_secs)
    }

    /// Replace the account's limits with a full snapshot (such as `get_usage` or Antigravity's
    /// quota query), dropping windows that are no longer reported.
    pub fn replace(&mut self, mut windows: Vec<UsageWindow>) {
        windows.sort_by_key(|w| order(&w.id));
        self.windows = windows;
    }

    /// Fold in a partial live update from `claude`'s stream. Those updates carry only the
    /// utilization and reset time, so what `get_usage` said about a window is kept.
    pub fn merge(&mut self, windows: Vec<UsageWindow>) {
        for window in windows {
            match self.windows.iter_mut().find(|w| w.id == window.id) {
                Some(existing) => {
                    existing.utilization = window.utilization;
                    existing.resets_at = window.resets_at.or(existing.resets_at);
                    existing.severity = window.severity.or(existing.severity.take());
                    existing.scope = window.scope.or(existing.scope.take());
                    existing.spend = window.spend.or(existing.spend.take());
                }
                None => self.windows.push(window),
            }
        }
        self.windows.sort_by_key(|w| order(&w.id));
    }

    /// A subscription: its cost is Claude's estimate, not a charge.
    pub fn is_subscription(&self) -> bool {
        match self.plan.as_deref() {
            Some(plan) => matches!(plan, "pro" | "max"),
            None => self.windows.iter().any(|w| w.spend.is_none() && !w.id.starts_with("spend_")),
        }
    }
}

/// What's kept in `usage.json`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Saved {
    /// Usage by account id.
    #[serde(default)]
    pub accounts: HashMap<String, AccountUsage>,
    /// The context window each model last reported, by its short name ("Opus 5.5"), so a
    /// thread that hasn't started yet can show the room it will have.
    #[serde(default)]
    pub context_windows: HashMap<String, u64>,
}

/// Every account's usage and every model's context window, saved as they change.
#[derive(Default)]
pub struct Usage {
    saved: Saved,
    /// Where it's saved; nothing is saved when `None`.
    file: Option<PathBuf>,
    /// Accounts whose usage is currently being refreshed in the background.
    refreshing: HashSet<String>,
}

impl Global for Usage {}

impl Usage {
    /// Read what was saved in `file` and keep saving there. A missing or unreadable file
    /// starts empty.
    pub fn load(cx: &mut App, file: PathBuf) {
        let saved = std::fs::read_to_string(&file)
            .ok()
            .and_then(|text| {
                serde_json::from_str(&text).inspect_err(|err| eprintln!("tj: ignoring {}: {err}", file.display())).ok()
            })
            .unwrap_or_default();
        cx.set_global(Usage { saved, file: Some(file), refreshing: HashSet::new() });
    }

    /// A prior launcher may have saved another account's limits under this id.
    pub fn discard_mismatched_plan(cx: &mut App, account: &str, plan: &str) {
        if Self::get(cx, account)
            .and_then(|u| u.plan.as_deref())
            .is_some_and(|cached| !cached.eq_ignore_ascii_case(plan))
        {
            let usage = cx.default_global::<Usage>();
            usage.saved.accounts.remove(account);
            usage.save();
        }
    }

    pub fn get<'a>(cx: &'a App, account: &str) -> Option<&'a AccountUsage> {
        cx.try_global::<Usage>()?.saved.accounts.get(account)
    }

    /// Whether `account`'s saved usage is missing or older than `max_age_secs`.
    pub fn is_stale(cx: &App, account: &str, now: i64, max_age_secs: i64) -> bool {
        if max_age_secs <= 0 {
            return false;
        }
        Self::get(cx, account).is_none_or(|u| u.is_stale(now, max_age_secs))
    }

    pub fn is_refreshing(cx: &App, account: &str) -> bool {
        cx.try_global::<Usage>().is_some_and(|u| u.refreshing.contains(account))
    }

    /// Mark `account` as refreshing; returns `false` if a refresh is already in flight.
    pub fn start_refresh(cx: &mut App, account: &str) -> bool {
        if Self::is_refreshing(cx, account) {
            return false;
        }
        cx.default_global::<Usage>().refreshing.insert(account.to_string())
    }

    pub fn finish_refresh(cx: &mut App, account: &str) {
        if Self::is_refreshing(cx, account) {
            cx.default_global::<Usage>().refreshing.remove(account);
        }
    }

    pub fn update(cx: &mut App, account: &str, f: impl FnOnce(&mut AccountUsage)) {
        let usage = cx.default_global::<Usage>();
        let entry = usage.saved.accounts.entry(account.to_string()).or_default();
        let before = entry.clone();
        f(entry);
        if *entry != before {
            usage.save();
        }
    }

    pub fn context_window(cx: &App, model: &str) -> Option<u64> {
        cx.try_global::<Usage>()?.saved.context_windows.get(model).copied()
    }

    pub fn set_context_window(cx: &mut App, model: String, window: u64) {
        let usage = cx.default_global::<Usage>();
        if usage.saved.context_windows.insert(model, window) != Some(window) {
            usage.save();
        }
    }

    /// Write atomically, like the state file; a failure only costs the numbers after a restart.
    fn save(&self) {
        let Some(file) = &self.file else { return };
        let result = (|| -> anyhow::Result<()> {
            if let Some(dir) = file.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let tmp = file.with_extension("json.tmp");
            std::fs::write(&tmp, serde_json::to_vec_pretty(&self.saved)?)?;
            std::fs::rename(&tmp, file)?;
            Ok(())
        })();
        if let Err(err) = result {
            eprintln!("tj: couldn't save {}: {err:#}", file.display());
        }
    }
}

/// Shortest window first, then the rest as the server sent them.
fn order(id: &str) -> u8 {
    match id {
        "five_hour" => 0,
        "seven_day" => 1,
        "spend_daily" => 2,
        "spend_weekly" => 3,
        "spend_monthly" => 4,
        _ => 5,
    }
}

/// How the status column names a window, and its emoji.
pub fn label(window: &UsageWindow) -> (&'static str, String) {
    let scoped = |name: &str| match &window.scope {
        Some(scope) => format!("{name} · {scope}"),
        None => name.to_string(),
    };
    match window.id.as_str() {
        "five_hour" => ("⏱️", "5-hour".into()),
        "seven_day" => ("📅", "Weekly".into()),
        "spend_daily" => ("💸", "Daily spend".into()),
        "spend_weekly" => ("💸", "Weekly spend".into()),
        "spend_monthly" => ("💳", "Monthly spend".into()),
        id if id.starts_with("five_hour") => ("⏱️", scoped("5-hour")),
        id if id.starts_with("seven_day") || id.starts_with("weekly") => ("📅", scoped("Weekly")),
        id if id.starts_with("monthly") => ("🗓️", scoped("Monthly")),
        id if id.starts_with("spend_") => ("💸", format!("{} spend", capitalize(&id["spend_".len()..]))),
        id => ("📊", scoped(&capitalize(&id.replace('_', " ")))),
    }
}

/// Whether a window is worth a row. A model's own weekly window is shown only once the server
/// says it's getting close; the account's windows always are.
pub fn shown(window: &UsageWindow) -> bool {
    window.always_shown || window.scope.is_none() || window.severity.as_deref().is_some_and(|s| s != "normal")
}

fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    chars.next().map(|c| c.to_uppercase().chain(chars).collect()).unwrap_or_default()
}

/// "USD" -> "$"; other currencies keep their code.
pub fn money(amount: f64, currency: &str) -> String {
    let symbol = match currency.to_ascii_uppercase().as_str() {
        "USD" | "CAD" | "AUD" => "$",
        "EUR" => "€",
        "GBP" => "£",
        _ => return format!("{amount:.2} {currency}"),
    };
    if amount >= 100.0 { format!("{symbol}{amount:.0}") } else { format!("{symbol}{amount:.2}") }
}

/// When a window resets, from `now`: "in 2h 14m", "in 45m", or a day and time further out.
pub fn resets_in(resets_at: i64, now: i64) -> Option<String> {
    let left = resets_at - now;
    if left <= 0 {
        return None;
    }
    let (hours, minutes) = (left / 3600, (left % 3600) / 60);
    Some(match hours {
        0 => format!("in {}m", minutes.max(1)),
        1..24 => format!("in {hours}h {minutes}m"),
        _ => {
            use chrono::TimeZone as _;
            let at = chrono::Local.timestamp_opt(resets_at, 0).single()?;
            if hours < 24 * 6 { at.format("%a %-I %P").to_string() } else { at.format("%b %-d").to_string() }
        }
    })
}

/// How long ago a usage snapshot was read: "just now", "12m ago", "2h ago", or "3d ago".
pub fn checked_ago(updated_at: i64, now: i64) -> String {
    let elapsed = now.saturating_sub(updated_at);
    match elapsed {
        ..60 => "just now".into(),
        60..3600 => format!("{}m ago", elapsed / 60),
        3600..86400 => format!("{}h ago", elapsed / 3600),
        _ => format!("{}d ago", elapsed / 86400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::Spend;

    fn window(id: &str, utilization: f64) -> UsageWindow {
        UsageWindow { id: id.into(), utilization, ..Default::default() }
    }

    #[gpui_kit::test]
    fn usage_and_context_windows_survive_a_restart(cx: &mut gpui_kit::TestAppContext) {
        let file = std::env::temp_dir().join(format!("tj-usage-{}", crate::store::new_id())).join("usage.json");
        cx.update(|cx| {
            Usage::load(cx, file.clone());
            assert_eq!(Usage::get(cx, "personal"), None, "nothing saved yet");
            Usage::update(cx, "personal", |u| {
                u.plan = Some("max".into());
                u.merge(vec![window("five_hour", 0.42)]);
            });
            Usage::set_context_window(cx, "Opus 5.5".into(), 1_000_000);
        });
        // A new app: what the last one heard comes back from the file.
        let restarted = gpui_kit::TestAppContext::single();
        restarted.update(|cx| {
            Usage::load(cx, file.clone());
            let personal = Usage::get(cx, "personal").unwrap();
            assert_eq!(personal.plan.as_deref(), Some("max"));
            assert_eq!(personal.windows[0].utilization, 0.42);
            assert_eq!(Usage::context_window(cx, "Opus 5.5"), Some(1_000_000));
        });
        std::fs::write(&file, "not json").unwrap();
        restarted.update(|cx| {
            Usage::load(cx, file.clone());
            assert_eq!(Usage::get(cx, "personal"), None, "an unreadable file starts empty");
        });
    }

    #[test]
    fn live_updates_keep_what_get_usage_said() {
        let mut usage = AccountUsage::default();
        usage.replace(vec![
            UsageWindow { severity: Some("normal".into()), resets_at: Some(100), ..window("seven_day", 0.1) },
            window("five_hour", 0.2),
        ]);
        usage.merge(vec![window("seven_day", 0.3)]);
        let ids: Vec<_> = usage.windows.iter().map(|w| w.id.as_str()).collect();
        assert_eq!(ids, ["five_hour", "seven_day"]);
        assert_eq!(usage.windows[1].utilization, 0.3);
        assert_eq!(usage.windows[1].resets_at, Some(100));
        assert_eq!(usage.windows[1].severity.as_deref(), Some("normal"));
    }

    #[test]
    fn full_snapshot_drops_stale_windows() {
        let spend = Spend { used: 749.29, limit: Some(1000.0), currency: "USD".into() };
        let mut usage = AccountUsage {
            plan: Some("max".into()),
            windows: vec![
                window("seven_day", 0.09),
                UsageWindow { spend: Some(spend), ..window("spend_monthly", 0.75) },
            ],
            ..Default::default()
        };
        usage.replace(vec![window("seven_day", 0.11), window("five_hour", 0.2)]);
        let ids: Vec<_> = usage.windows.iter().map(|w| w.id.as_str()).collect();
        assert_eq!(ids, ["five_hour", "seven_day"]);
        assert_eq!(usage.windows[1].utilization, 0.11);

        usage.replace(Vec::new());
        assert!(usage.windows.is_empty());
    }

    #[gpui_kit::test]
    fn wrong_plan_is_discarded_only_for_the_affected_account(cx: &mut gpui_kit::TestAppContext) {
        cx.update(|cx| {
            for id in ["personal", "work"] {
                Usage::update(cx, id, |u| u.plan = Some("enterprise".into()));
            }
            Usage::discard_mismatched_plan(cx, "personal", "max");
            Usage::discard_mismatched_plan(cx, "work", "enterprise");
            assert!(Usage::get(cx, "personal").is_none());
            assert!(Usage::get(cx, "work").is_some());
        });
    }

    #[test]
    fn a_spending_limit_is_not_a_subscription() {
        let spend = Spend { used: 271.4, limit: Some(500.0), currency: "USD".into() };
        let usage = AccountUsage {
            plan: Some("enterprise".into()),
            windows: vec![UsageWindow { spend: Some(spend), ..window("spend_monthly", 0.54) }],
            ..Default::default()
        };
        assert!(!usage.is_subscription());
        assert!(AccountUsage { plan: Some("max".into()), ..Default::default() }.is_subscription());
    }

    #[test]
    fn labels_and_amounts() {
        assert_eq!(label(&window("five_hour", 0.0)).1, "5-hour");
        assert_eq!(label(&window("spend_monthly", 0.0)).1, "Monthly spend");
        assert_eq!(
            label(&UsageWindow { scope: Some("Fable".into()), ..window("weekly_scoped:Fable", 0.0) }).1,
            "Weekly · Fable"
        );
        assert_eq!(money(271.4, "USD"), "$271");
        assert_eq!(money(7.268, "usd"), "$7.27");
        assert_eq!(resets_in(10_000, 10_000), None);
        assert_eq!(resets_in(10_000 + 2 * 3600 + 14 * 60, 10_000).as_deref(), Some("in 2h 14m"));
        assert_eq!(resets_in(10_030, 10_000).as_deref(), Some("in 1m"));
        assert_eq!(checked_ago(10_000, 10_045), "just now");
        assert_eq!(checked_ago(10_000, 10_000 + 12 * 60), "12m ago");
        assert_eq!(checked_ago(10_000, 10_000 + 3 * 3600), "3h ago");
        assert_eq!(checked_ago(10_000, 10_000 + 2 * 86400), "2d ago");
    }

    #[gpui_kit::test]
    fn staleness_and_refresh_state(cx: &mut gpui_kit::TestAppContext) {
        let file = std::env::temp_dir().join(format!("tj-usage-stale-{}", crate::store::new_id())).join("usage.json");
        cx.update(|cx| {
            Usage::load(cx, file.clone());
            assert!(Usage::is_stale(cx, "personal", 1_000, 900), "missing account is stale");
            assert!(!Usage::is_stale(cx, "personal", 1_000, 0), "0 disables staleness checks");
            Usage::update(cx, "personal", |u| {
                u.updated_at = Some(1_000);
                u.replace(vec![window("five_hour", 0.1)]);
            });
            assert!(!Usage::is_stale(cx, "personal", 1_899, 900));
            assert!(Usage::is_stale(cx, "personal", 1_900, 900));
            assert!(Usage::start_refresh(cx, "personal"));
            assert!(!Usage::start_refresh(cx, "personal"), "deduplicates in-flight refreshes");
            assert!(Usage::is_refreshing(cx, "personal"));
            Usage::finish_refresh(cx, "personal");
            assert!(!Usage::is_refreshing(cx, "personal"));
        });
        // `updated_at` survives reload; files saved without it load as `None` (stale).
        let restarted = gpui_kit::TestAppContext::single();
        restarted.update(|cx| {
            Usage::load(cx, file.clone());
            assert_eq!(Usage::get(cx, "personal").unwrap().updated_at, Some(1_000));
            assert!(!Usage::is_stale(cx, "personal", 1_500, 900));
        });
        std::fs::write(&file, r#"{"accounts":{"personal":{"plan":"max","windows":[]}}}"#).unwrap();
        restarted.update(|cx| {
            Usage::load(cx, file.clone());
            assert_eq!(Usage::get(cx, "personal").unwrap().updated_at, None);
            assert!(Usage::is_stale(cx, "personal", 1_500, 900));
        });
    }
}
