//! TJ's own settings, in `settings.toml` next to `accounts.toml`.
//!
//! As in the rest of the app family, how see-through the sidebar is belongs to the app,
//! not to the theme: a switch (off by default) and an opacity (0.8 by default).

use std::collections::BTreeMap;
use std::fs;

use serde::{Deserialize, Serialize};

use crate::agent::AgentKind;
use crate::store::Paths;

/// The AI tool and account newly added projects start with.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectDefault {
    pub agent: AgentKind,
    /// Claude account id when `agent == AgentKind::Claude`; `None` for other agents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Take colours from the active Omarchy theme, live.
    pub follow_omarchy_theme: bool,
    pub transparent_sidebar: bool,
    /// 0.3 to 1.0; used while `transparent_sidebar` is on.
    pub sidebar_opacity: f32,
    /// How long the cursor takes to glide to a new place after a key, and each fade of its
    /// blink, in milliseconds (0: it jumps and blinks on and off). An old `cursor_trail` is
    /// ignored.
    pub cursor_glide_ms: u32,
    /// The UI font's family; `None` for the default (see `fonts`).
    pub ui_font: Option<String>,
    /// The monospace family, for code, tool output and the terminal; `None` for the default.
    pub mono_font: Option<String>,
    /// Ask the agent to end finished work with an 80/20 summary (see `summary`); new sessions only.
    pub eighty_twenty: bool,
    /// How pull request drafts are written, in Markdown; `None` for TJ's own (`pr_draft::GUIDANCE`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pull_request_style: Option<String>,
    /// Refresh an account's usage in the background when the saved reading is older than this
    /// many minutes (`0` turns automatic refresh off).
    pub usage_refresh_minutes: u32,
    /// Show password prompts on paired phones and let them answer (see `askpass`).
    pub phone_prompts: bool,
    /// The AI tool and account newly added projects start with; when absent, falls back to
    /// Claude on the default account in `accounts.toml`. A table, so after the plain values.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_project_default: Option<ProjectDefault>,
    /// Shortcuts changed from their defaults: a command's id (see `keybindings::COMMANDS`) and
    /// its keys; an empty list leaves it without one. A table, so after the plain values.
    pub keybindings: BTreeMap<String, Vec<String>>,
    /// The model each background job runs on, by job id (see `helper::Job`); a job left out
    /// runs Haiku on the thread's own account. A table, so after the plain values.
    pub helper_models: BTreeMap<String, crate::helper::Choice>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            follow_omarchy_theme: true,
            transparent_sidebar: false,
            sidebar_opacity: 0.8,
            cursor_glide_ms: 100,
            ui_font: None,
            mono_font: None,
            eighty_twenty: true,
            pull_request_style: None,
            usage_refresh_minutes: Self::DEFAULT_USAGE_REFRESH_MINUTES,
            phone_prompts: true,
            new_project_default: None,
            keybindings: BTreeMap::new(),
            helper_models: BTreeMap::new(),
        }
    }
}

impl gpui_kit::Global for Settings {}

impl Settings {
    pub const MIN_OPACITY: f32 = 0.3;
    pub const DEFAULT_USAGE_REFRESH_MINUTES: u32 = 15;
    /// Preset staleness thresholds offered in Settings -> General (minutes; `0` is off).
    pub const USAGE_REFRESH_CHOICES: [u32; 5] = [0, 5, 15, 30, 60];

    /// The staleness threshold in seconds, or `0` when automatic refresh is off.
    pub fn usage_refresh_secs(&self) -> i64 {
        i64::from(self.usage_refresh_minutes) * 60
    }

    /// The model `job` runs on.
    pub fn helper(&self, job: crate::helper::Job) -> crate::helper::Choice {
        self.helper_models.get(job.id()).cloned().unwrap_or_default()
    }

    /// Run `job` on `choice`; the default is left out of the file.
    pub fn set_helper(&mut self, job: crate::helper::Job, choice: crate::helper::Choice) {
        if choice == crate::helper::Choice::default() {
            self.helper_models.remove(job.id());
        } else {
            self.helper_models.insert(job.id().to_string(), choice);
        }
    }
    /// The slowest cursor animation the settings offer.
    pub const MAX_GLIDE_MS: u32 = 300;

    pub fn load(paths: &Paths) -> Self {
        fs::read_to_string(paths.config_dir.join("settings.toml"))
            .ok()
            .and_then(|text| toml::from_str::<Self>(&text).ok())
            .map(|mut s| {
                s.cursor_glide_ms = s.cursor_glide_ms.min(Self::MAX_GLIDE_MS);
                s
            })
            .unwrap_or_default()
    }

    pub fn save(&self, paths: &Paths) -> anyhow::Result<()> {
        fs::create_dir_all(&paths.config_dir)?;
        fs::write(paths.config_dir.join("settings.toml"), toml::to_string_pretty(self)?)?;
        Ok(())
    }

    /// Whether the sidebar is drawn see-through: the saved switch, except while the
    /// system is in power-saver (`power_profile`), which turns the compositor's blur off, so
    /// they are drawn opaque until it ends. The saved switch itself doesn't change.
    pub fn draws_transparent(&self, power_saver: bool) -> bool {
        self.transparent_sidebar && !power_saver
    }

    /// How opaque the sidebar is drawn.
    pub fn sidebar_alpha(&self, power_saver: bool) -> f32 {
        if self.draws_transparent(power_saver) { self.sidebar_opacity.clamp(Self::MIN_OPACITY, 1.0) } else { 1.0 }
    }

    /// How opaque a hovered row on the sidebar is: half the sidebar's own opacity, so it stays
    /// see-through with it.
    pub fn card_alpha(&self, power_saver: bool) -> f32 {
        self.sidebar_alpha(power_saver) * 0.5
    }
}

/// How opaque the sidebar is drawn now: the saved settings, opaque in power-saver.
pub fn sidebar_alpha(cx: &gpui_kit::App) -> f32 {
    cx.try_global::<Settings>().map_or(1.0, |s| s.sidebar_alpha(crate::power_profile::power_saver(cx)))
}

/// How opaque a hovered row on the sidebar is drawn now (see `Settings::card_alpha`).
pub fn card_alpha(cx: &gpui_kit::App) -> f32 {
    cx.try_global::<Settings>().map_or(0.5, |s| s.card_alpha(crate::power_profile::power_saver(cx)))
}

#[cfg(test)]
mod tests {
    use super::Settings;
    use crate::store::{Paths, new_id};

    #[test]
    fn defaults_save_and_load() {
        let paths = Paths::in_dir(&std::env::temp_dir().join(format!("tj-settings-{}", new_id())));
        assert_eq!(Settings::load(&paths), Settings::default());
        let mut settings = Settings {
            transparent_sidebar: true,
            sidebar_opacity: 0.6,
            cursor_glide_ms: 150,
            ui_font: Some("Noto Sans".into()),
            mono_font: Some("JetBrainsMono Nerd Font".into()),
            usage_refresh_minutes: 30,
            ..Default::default()
        };
        settings.keybindings.insert("find".into(), vec!["ctrl-alt-f".into()]);
        settings.keybindings.insert("grow_pane".into(), vec![]);
        settings.save(&paths).unwrap();
        assert_eq!(Settings::load(&paths), settings, "changed keys and fonts round-trip, an unbound key too");
        let old = "cursor_glide_ms = 90\ncursor_trail = true\n";
        std::fs::write(paths.config_dir.join("settings.toml"), old).unwrap();
        let loaded_old = Settings::load(&paths);
        assert_eq!(loaded_old.cursor_glide_ms, 90, "a file from before the trail went still loads");
        assert_eq!(loaded_old.usage_refresh_minutes, 15, "missing refresh threshold defaults to 15 minutes");
        assert_eq!(Settings::default().usage_refresh_secs(), 900);
        assert_eq!(Settings { usage_refresh_minutes: 0, ..Default::default() }.usage_refresh_secs(), 0);
        assert_eq!(settings.sidebar_alpha(false), 0.6);
        assert_eq!(settings.card_alpha(false), 0.3, "rows are half as opaque as the sidebar");
        assert_eq!(Settings::default().sidebar_alpha(false), 1.0, "off means opaque");
        assert_eq!(Settings { transparent_sidebar: true, sidebar_opacity: 0.0, ..settings }.sidebar_alpha(false), 0.3);
    }

    #[test]
    fn power_saver_draws_opaque_without_changing_the_settings() {
        let off = Settings::default();
        let on = Settings { transparent_sidebar: true, sidebar_opacity: 0.6, ..Default::default() };
        assert!(on.draws_transparent(false));
        assert!(!on.draws_transparent(true), "power-saver overrides the switch");
        assert!(!off.draws_transparent(false));
        assert!(!off.draws_transparent(true));
        assert_eq!(on.sidebar_alpha(true), 1.0);
        assert_eq!(on.card_alpha(true), 0.5, "cards as with the switch off");
        assert_eq!(on.sidebar_alpha(true), off.sidebar_alpha(false), "exactly as if the switch were off");
        assert!(on.transparent_sidebar && on.sidebar_opacity == 0.6, "the saved values stay");
    }
}
