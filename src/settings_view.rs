//! The settings modal: General, Accounts, Models, Appearance, Keybindings and About, as tabs.
//!
//! It works from the keyboard (ROADMAP.md, "Keyboard rules"): Ctrl+PageUp/PageDown switch
//! tabs, Up/Down pick a row, Enter or Space toggles a switch, cycles a choice, edits an
//! account or starts recording a shortcut, Left/Right turn a switch off or on, step a slider
//! or a choice, and Escape closes. On the Accounts tab, Enter edits the picked account (or
//! adds one), Backspace/Delete removes it, and R rechecks logins on disk. On the Keybindings
//! tab, Enter records a new key (the next key pressed, with Escape cancelling), Backspace
//! leaves the command without one, and R gives back its default. A key given to one command
//! is taken from any other that had it.
//!
//! The font rows and account editor open in place of the tab's rows: Enter accepts and Escape
//! goes back. On a font row, Left/Right step to the previous or next family and Backspace
//! gives back the default.

use std::path::Path;
use std::sync::{Arc, LazyLock};

use gpui_kit::assets::IconName;
use gpui_kit::base::{h_flex, v_flex};
use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
    input::{Input, InputEvent, InputState, MoveDown, MoveUp, Textarea, TextareaState},
    menu::{DropdownMenu as _, PopupMenuItem},
    slider::{Slider, SliderEvent, SliderState, SliderValue},
    switch::Switch,
    tab::{Tab, TabBar},
};
use gpui_kit::{TestSupportExt as _, prelude::FluentBuilder as _, *};

use crate::accounts::{AccountGuard, AccountStatus, LoginState};
use crate::agent::AgentKind;
use crate::helper::Job;
use crate::keybindings::{self, COMMANDS, Group};
use crate::settings::Settings;
use crate::workspace::Workspace;

const CONTEXT: &str = "SettingsModal";
const BODY_HEIGHT: f32 = 430.;
const OPACITY_STEP: f32 = 0.05;
const GLIDE_STEP: f32 = 10.;
const FONT_ROW_HEIGHT: f32 = 32.;
/// The font list's height: the body less the filter above it.
const FONT_LIST_HEIGHT: f32 = BODY_HEIGHT - 44.;

gpui_kit::actions!(settings_view, [Up, Down, Left, Right, Activate, Clear, Reset, NextTab, PreviousTab]);

pub fn bindings() -> Vec<KeyBinding> {
    let c = Some(CONTEXT);
    vec![
        KeyBinding::new("up", Up, c),
        KeyBinding::new("down", Down, c),
        KeyBinding::new("left", Left, c),
        KeyBinding::new("right", Right, c),
        KeyBinding::new("enter", Activate, c),
        KeyBinding::new("space", Activate, c),
        KeyBinding::new("backspace", Clear, c),
        KeyBinding::new("delete", Clear, c),
        KeyBinding::new("r", Reset, c),
        KeyBinding::new("ctrl-pagedown", NextTab, c),
        KeyBinding::new("ctrl-pageup", PreviousTab, c),
    ]
}

const CODEX_ACP_INSTALL_CMD: &str = "npm install -g @agentclientprotocol/codex-acp";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsTab {
    General,
    Accounts,
    Models,
    Appearance,
    Keybindings,
    About,
}

impl SettingsTab {
    const ALL: [SettingsTab; 6] = [
        SettingsTab::General,
        SettingsTab::Accounts,
        SettingsTab::Models,
        SettingsTab::Appearance,
        SettingsTab::Keybindings,
        SettingsTab::About,
    ];

    fn title(self) -> &'static str {
        match self {
            SettingsTab::General => "General",
            SettingsTab::Accounts => "Accounts",
            SettingsTab::Models => "Models",
            SettingsTab::Appearance => "Appearance",
            SettingsTab::Keybindings => "Keybindings",
            SettingsTab::About => "About",
        }
    }

    fn index(self) -> usize {
        Self::ALL.iter().position(|t| *t == self).unwrap_or(0)
    }
}

/// A row that can be picked from the keyboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RowKind {
    NewProjectDefault,
    EightyTwenty,
    UsageRefresh,
    PairPhone,
    PhonePrompts,
    /// A configured Claude account on the Accounts tab, by index in `Accounts::accounts`.
    ClaudeAccount(usize),
    /// The "Add Claude account" action row on the Accounts tab.
    AddClaudeAccount,
    /// Another installed AI tool on the Accounts tab (e.g. Antigravity).
    ToolAccount(AgentKind),
    FollowTheme,
    UiFont,
    MonoFont,
    TransparentSidebar,
    Opacity,
    CursorAnimation,
    /// A background job's model, by its index in [`Job::ALL`].
    Helper(usize),
    /// How pull request drafts are written.
    PullRequestStyle,
    /// A command, by its index in [`COMMANDS`].
    Key(usize),
}

impl RowKind {
    fn font(self) -> Option<FontKind> {
        match self {
            RowKind::UiFont => Some(FontKind::Ui),
            RowKind::MonoFont => Some(FontKind::Mono),
            _ => None,
        }
    }
}

/// Which of the two fonts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FontKind {
    Ui,
    Mono,
}

impl FontKind {
    fn label(self) -> &'static str {
        match self {
            FontKind::Ui => "Interface font",
            FontKind::Mono => "Monospace font",
        }
    }

    fn row(self) -> RowKind {
        match self {
            FontKind::Ui => RowKind::UiFont,
            FontKind::Mono => RowKind::MonoFont,
        }
    }

    /// The family settings pick; `None` for the default.
    fn picked(self, settings: &Settings) -> Option<String> {
        match self {
            FontKind::Ui => settings.ui_font.clone(),
            FontKind::Mono => settings.mono_font.clone(),
        }
    }

    fn set(self, settings: &mut Settings, family: Option<String>) {
        match self {
            FontKind::Ui => settings.ui_font = family,
            FontKind::Mono => settings.mono_font = family,
        }
    }

    fn default_name(self, cx: &mut App) -> SharedString {
        let defaults = crate::fonts::defaults(cx);
        match self {
            FontKind::Ui => defaults.ui,
            FontKind::Mono => defaults.mono,
        }
    }

    /// The families it can be, with `None` (the default) first.
    fn choices(self, cx: &mut App) -> Vec<Option<String>> {
        let families = match self {
            FontKind::Ui => crate::fonts::ui_choices(cx),
            FontKind::Mono => crate::fonts::mono_choices(cx),
        };
        std::iter::once(None).chain(families.iter().cloned().map(Some)).collect()
    }
}

/// The font list shown in place of the Appearance rows.
struct FontPicker {
    kind: FontKind,
    filter: Entity<InputState>,
    /// The row picked, in the filtered list.
    row: usize,
    scroll: UniformListScrollHandle,
    _events: Subscription,
}

/// Inline form shown in place of the Accounts rows to add or edit a Claude account.
struct AccountEditor {
    /// `None` when adding a new account; `Some(id)` when editing an existing one.
    editing_id: Option<String>,
    name: Entity<InputState>,
    config_dir: Entity<InputState>,
    error: Option<SharedString>,
}

pub struct SettingsView {
    workspace: WeakEntity<Workspace>,
    focus: FocusHandle,
    tab: SettingsTab,
    /// The picked row, in the tab's [`Self::rows`].
    row: usize,
    /// The command whose new key is being waited for.
    recording: Option<&'static str>,
    /// What the last change did, or why it couldn't ("Ctrl+Alt+N was taken from ...").
    note: Option<SharedString>,
    fonts: Option<FontPicker>,
    account_editor: Option<AccountEditor>,
    /// The guidance for pull request drafts being edited, in place of the Models rows.
    style_editor: Option<Entity<TextareaState>>,
    opacity_slider: Entity<SliderState>,
    glide_slider: Entity<SliderState>,
    scroll: ScrollHandle,
    _subscriptions: Vec<Subscription>,
}

impl SettingsView {
    pub fn new(workspace: WeakEntity<Workspace>, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let settings = cx.try_global::<Settings>().cloned().unwrap_or_default();
        let opacity_slider = cx.new(|_| {
            SliderState::new()
                .min(Settings::MIN_OPACITY)
                .max(1.0)
                .step(OPACITY_STEP)
                .default_value(settings.sidebar_opacity)
        });
        let glide_slider = cx.new(|_| {
            SliderState::new()
                .min(0.)
                .max(Settings::MAX_GLIDE_MS as f32)
                .step(GLIDE_STEP)
                .default_value(settings.cursor_glide_ms as f32)
        });
        let opacity_events = cx.subscribe(&opacity_slider, |this, _, event: &SliderEvent, cx| {
            let (SliderEvent::Change(value) | SliderEvent::Release(value)) = event;
            if let SliderValue::Single(opacity) = *value {
                this.change(cx, |s| s.sidebar_opacity = opacity);
            }
        });
        let glide_events = cx.subscribe(&glide_slider, |this, _, event: &SliderEvent, cx| {
            let (SliderEvent::Change(value) | SliderEvent::Release(value)) = event;
            if let SliderValue::Single(ms) = *value {
                let ms = ms.round().max(0.) as u32;
                this.change(cx, |s| s.cursor_glide_ms = ms);
            }
        });
        let guard_observer = cx.observe_global::<AccountGuard>(|_, cx| cx.notify());
        // While a shortcut is being recorded, the next key goes to it, before any binding (or
        // the dialog's Escape) can act on it. While a font list or account editor shows, Enter
        // accepts and Escape goes back to the rows, where the dialog would take either to close.
        let view = cx.entity().downgrade();
        let recorder = cx.intercept_keystrokes(move |event, window, cx| {
            let Some(view) = view.upgrade() else { return };
            if view.read(cx).fonts.is_some() {
                let ks = &event.keystroke;
                if ks.modifiers == Modifiers::none() && matches!(ks.key.as_str(), "escape" | "enter") {
                    cx.stop_propagation();
                    let enter = ks.key == "enter";
                    view.update(
                        cx,
                        |v, cx| if enter { v.use_picked_font(window, cx) } else { v.close_fonts(window, cx) },
                    );
                }
                return;
            }
            if view.read(cx).style_editor.is_some() {
                let ks = &event.keystroke;
                let done: fn(&mut Self, &mut Window, &mut Context<Self>) = match (ks.modifiers, ks.key.as_str()) {
                    (m, "escape") if m == Modifiers::none() => Self::close_style_editor,
                    (m, "enter") if m == Modifiers::control() => Self::save_style_editor,
                    (m, "r") if m == Modifiers::alt() => Self::reset_style_editor,
                    _ => return,
                };
                cx.stop_propagation();
                view.update(cx, |v, cx| done(v, window, cx));
                return;
            }
            if view.read(cx).account_editor.is_some() {
                let ks = &event.keystroke;
                if ks.modifiers == Modifiers::none() {
                    match ks.key.as_str() {
                        "escape" => {
                            cx.stop_propagation();
                            view.update(cx, |v, cx| v.close_account_editor(window, cx));
                        }
                        "enter" => {
                            cx.stop_propagation();
                            view.update(cx, |v, cx| v.save_account_editor(window, cx));
                        }
                        "tab" | "down" | "up" => {
                            cx.stop_propagation();
                            view.update(cx, |v, cx| v.toggle_account_editor_field(window, cx));
                        }
                        _ => {}
                    }
                } else if ks.modifiers == Modifiers::shift() && ks.key == "tab" {
                    cx.stop_propagation();
                    view.update(cx, |v, cx| v.toggle_account_editor_field(window, cx));
                }
                return;
            }
            if view.read(cx).recording.is_none() {
                return;
            }
            cx.stop_propagation();
            let keystroke = event.keystroke.clone();
            view.update(cx, |v, cx| v.record(&keystroke, window, cx));
        });
        Self {
            workspace,
            focus: cx.focus_handle(),
            tab: SettingsTab::General,
            row: 0,
            recording: None,
            note: None,
            fonts: None,
            account_editor: None,
            style_editor: None,
            opacity_slider,
            glide_slider,
            scroll: ScrollHandle::new(),
            _subscriptions: vec![opacity_events, glide_events, guard_observer, recorder],
        }
    }

    pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.focus.focus(window, cx);
    }

    #[cfg(test)]
    pub fn recording(&self) -> Option<&'static str> {
        self.recording
    }

    /// The font whose list shows.
    #[cfg(test)]
    pub fn picking_font(&self) -> Option<FontKind> {
        self.fonts.as_ref().map(|f| f.kind)
    }

    #[cfg(test)]
    pub fn active_tab(&self) -> SettingsTab {
        self.tab
    }

    /// Change the settings through the workspace, which saves them and applies what changed.
    fn change(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut Settings)) {
        let _ = self.workspace.update(cx, |w, cx| w.update_settings(cx, change));
        cx.notify();
    }

    pub fn select_tab(&mut self, tab: SettingsTab, cx: &mut Context<Self>) {
        if self.tab != tab {
            self.tab = tab;
            self.row = 0;
            self.recording = None;
            self.note = None;
            self.fonts = None;
            self.account_editor = None;
            self.style_editor = None;
            self.scroll.set_offset(point(px(0.), px(0.)));
        }
        cx.notify();
    }

    fn step_tab(&mut self, step: isize, cx: &mut Context<Self>) {
        let count = SettingsTab::ALL.len() as isize;
        let next = (self.tab.index() as isize + step).rem_euclid(count) as usize;
        self.select_tab(SettingsTab::ALL[next], cx);
    }

    /// The active tab's keyboard-selectable rows, top to bottom.
    fn rows(&self, cx: &App) -> Vec<RowKind> {
        match self.tab {
            SettingsTab::General => {
                vec![
                    RowKind::NewProjectDefault,
                    RowKind::EightyTwenty,
                    RowKind::UsageRefresh,
                    RowKind::PairPhone,
                    RowKind::PhonePrompts,
                ]
            }
            SettingsTab::Accounts => {
                let Some(workspace) = self.workspace.upgrade() else { return Vec::new() };
                let w = workspace.read(cx);
                let mut rows: Vec<RowKind> = (0..w.accounts().accounts.len()).map(RowKind::ClaudeAccount).collect();
                rows.push(RowKind::AddClaudeAccount);
                for agent in w.installed_tools().account_tools() {
                    rows.push(RowKind::ToolAccount(agent));
                }
                rows
            }
            SettingsTab::Models => {
                (0..Job::ALL.len()).map(RowKind::Helper).chain([RowKind::PullRequestStyle]).collect()
            }
            SettingsTab::Appearance => vec![
                RowKind::FollowTheme,
                RowKind::UiFont,
                RowKind::MonoFont,
                RowKind::TransparentSidebar,
                RowKind::Opacity,
                RowKind::CursorAnimation,
            ],
            SettingsTab::Keybindings => Group::ALL
                .iter()
                .flat_map(|g| COMMANDS.iter().enumerate().filter(move |(_, c)| c.group == *g).map(|(ix, _)| ix))
                .map(RowKind::Key)
                .collect(),
            SettingsTab::About => Vec::new(),
        }
    }

    fn step_row(&mut self, step: isize, cx: &mut Context<Self>) {
        let count = self.rows(cx).len();
        if count == 0 {
            return;
        }
        self.row = (self.row as isize + step).clamp(0, count as isize - 1) as usize;
        self.scroll.scroll_to_item(self.child_index(self.row, cx));
        cx.notify();
    }

    /// Where row `row` sits among the scrolled body's children: some tabs have banners or
    /// section headings ahead of the rows.
    fn child_index(&self, row: usize, cx: &App) -> usize {
        match self.tab {
            SettingsTab::Keybindings => {
                let rows = self.rows(cx);
                let group_of = |r: &RowKind| match r {
                    RowKind::Key(ix) => Some(COMMANDS[*ix].group),
                    _ => None,
                };
                let Some(group) = rows.get(row).and_then(group_of) else { return row };
                let headings = Group::ALL.iter().position(|g| *g == group).unwrap_or(0) + 1;
                row + headings
            }
            // A line about the jobs comes first.
            SettingsTab::Models => row + 1,
            SettingsTab::General if row > 0 => row + 1,
            // Optional conflict banner + CLAUDE header + description come first,
            // and OTHER AI TOOLS has its own heading before tool rows.
            SettingsTab::Accounts => {
                let banner = usize::from(cx.try_global::<AccountGuard>().is_some_and(|g| g.claude.is_blocked()));
                let rows = self.rows(cx);
                let tool_heading = usize::from(matches!(rows.get(row), Some(RowKind::ToolAccount(_))));
                row + banner + 2 + tool_heading
            }
            _ => row,
        }
    }

    fn current(&self, cx: &App) -> Option<RowKind> {
        let rows = self.rows(cx);
        if rows.is_empty() {
            return None;
        }
        let ix = self.row.min(rows.len() - 1);
        rows.get(ix).copied()
    }

    fn pick(&mut self, row: RowKind, cx: &mut Context<Self>) {
        if let Some(ix) = self.rows(cx).iter().position(|r| *r == row) {
            self.row = ix;
            cx.notify();
        }
    }

    // ---------- keys ----------

    fn activate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.current(cx) {
            Some(RowKind::NewProjectDefault) => self.step_project_default(1, cx),
            Some(RowKind::EightyTwenty) => self.change(cx, |s| s.eighty_twenty = !s.eighty_twenty),
            Some(RowKind::PhonePrompts) => self.change(cx, |s| s.phone_prompts = !s.phone_prompts),
            Some(RowKind::UsageRefresh) => self.step_usage_refresh(1, true, cx),
            Some(RowKind::PairPhone) => self.pair_phone(cx),
            Some(RowKind::ClaudeAccount(ix)) => {
                if let Some(id) = self.claude_account_id(ix, cx) {
                    self.open_account_editor(Some(id), window, cx);
                }
            }
            Some(RowKind::AddClaudeAccount) => self.open_account_editor(None, window, cx),
            Some(RowKind::ToolAccount(agent)) => {
                let missing_codex_adapter = agent == AgentKind::Codex
                    && self.workspace.upgrade().is_some_and(|w| w.read(cx).installed_tools().codex_adapter_missing());
                if missing_codex_adapter {
                    self.install_codex_adapter(window, cx);
                } else {
                    self.sign_in_tool(agent, window, cx);
                }
            }
            Some(RowKind::FollowTheme) => self.change(cx, |s| s.follow_omarchy_theme = !s.follow_omarchy_theme),
            Some(RowKind::TransparentSidebar) => self.change(cx, |s| s.transparent_sidebar = !s.transparent_sidebar),
            Some(RowKind::UiFont) => self.open_fonts(FontKind::Ui, window, cx),
            Some(RowKind::MonoFont) => self.open_fonts(FontKind::Mono, window, cx),
            Some(RowKind::Opacity | RowKind::CursorAnimation) => self.step_value(1., window, cx),
            Some(RowKind::Key(ix)) => self.start_recording(COMMANDS[ix].id, cx),
            Some(RowKind::Helper(ix)) => self.step_helper(Job::ALL[ix], 1, cx),
            Some(RowKind::PullRequestStyle) => self.open_style_editor(window, cx),
            None => {}
        }
    }

    /// Left (-1) or Right (1) on the picked row.
    fn horizontal(&mut self, step: f32, window: &mut Window, cx: &mut Context<Self>) {
        let on = step > 0.;
        match self.current(cx) {
            Some(RowKind::PairPhone | RowKind::PullRequestStyle) => {}
            Some(RowKind::NewProjectDefault) => self.step_project_default(step as isize, cx),
            Some(RowKind::EightyTwenty) => self.change(cx, |s| s.eighty_twenty = on),
            Some(RowKind::PhonePrompts) => self.change(cx, |s| s.phone_prompts = on),
            Some(RowKind::UsageRefresh) => self.step_usage_refresh(step as isize, false, cx),
            Some(RowKind::FollowTheme) => self.change(cx, |s| s.follow_omarchy_theme = on),
            Some(RowKind::TransparentSidebar) => self.change(cx, |s| s.transparent_sidebar = on),
            Some(RowKind::UiFont) => self.step_font(FontKind::Ui, step as isize, cx),
            Some(RowKind::MonoFont) => self.step_font(FontKind::Mono, step as isize, cx),
            Some(RowKind::Opacity | RowKind::CursorAnimation) => self.step_value(step, window, cx),
            Some(RowKind::Helper(ix)) => self.step_helper(Job::ALL[ix], step as isize, cx),
            Some(RowKind::ClaudeAccount(_) | RowKind::AddClaudeAccount | RowKind::ToolAccount(_) | RowKind::Key(_))
            | None => {}
        }
    }

    /// Move a slider by one step, keeping its thumb in step with the setting.
    fn step_value(&mut self, step: f32, window: &mut Window, cx: &mut Context<Self>) {
        let settings = cx.try_global::<Settings>().cloned().unwrap_or_default();
        match self.current(cx) {
            Some(RowKind::Opacity) => {
                let value = (settings.sidebar_opacity + step * OPACITY_STEP).clamp(Settings::MIN_OPACITY, 1.0);
                let value = (value / OPACITY_STEP).round() * OPACITY_STEP;
                self.opacity_slider.update(cx, |s, cx| s.set_value(value, window, cx));
                self.change(cx, |s| s.sidebar_opacity = value);
            }
            Some(RowKind::CursorAnimation) => {
                let ms = (settings.cursor_glide_ms as f32 + step * GLIDE_STEP).clamp(0., Settings::MAX_GLIDE_MS as f32);
                self.glide_slider.update(cx, |s, cx| s.set_value(ms, window, cx));
                self.change(cx, |s| s.cursor_glide_ms = ms as u32);
            }
            _ => {}
        }
    }

    fn step_project_default(&mut self, step: isize, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.upgrade() else { return };
        let (options, current) = {
            let w = workspace.read(cx);
            (w.project_default_options(), w.effective_new_project_default(cx))
        };
        if options.is_empty() {
            return;
        }
        let at = options.iter().position(|o| o.value == current).unwrap_or(0) as isize;
        let next = options[(at + step).rem_euclid(options.len() as isize) as usize].value.clone();
        workspace.update(cx, |w, cx| w.set_new_project_default(next, cx));
        cx.notify();
    }

    fn step_usage_refresh(&mut self, step: isize, wrap: bool, cx: &mut Context<Self>) {
        let current =
            cx.try_global::<Settings>().map_or(Settings::DEFAULT_USAGE_REFRESH_MINUTES, |s| s.usage_refresh_minutes);
        let choices = usage_refresh_choices(current);
        let at = choices.iter().position(|&m| m == current).unwrap_or(0) as isize;
        let next = if wrap {
            (at + step).rem_euclid(choices.len() as isize) as usize
        } else {
            (at + step).clamp(0, choices.len() as isize - 1) as usize
        };
        let minutes = choices[next];
        if minutes != current {
            self.change(cx, |s| s.usage_refresh_minutes = minutes);
        }
    }

    /// Move `job` to the previous or next model its menu offers.
    fn step_helper(&mut self, job: Job, step: isize, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.upgrade() else { return };
        let options = workspace.read(cx).helper_options();
        if options.is_empty() {
            return;
        }
        let current = cx.try_global::<Settings>().map(|s| s.helper(job)).unwrap_or_default();
        let at = options.iter().position(|o| o.choice == current).map_or(-1, |ix| ix as isize);
        let next = options[(at + step).rem_euclid(options.len() as isize) as usize].choice.clone();
        self.change(cx, |s| s.set_helper(job, next));
    }

    fn start_recording(&mut self, id: &'static str, cx: &mut Context<Self>) {
        self.recording = Some(id);
        self.note = None;
        cx.notify();
    }

    /// The key pressed while recording: Escape gives up, a modifier on its own waits for the
    /// rest, and anything else becomes the command's key if it can be one.
    fn record(&mut self, keystroke: &Keystroke, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.recording else { return };
        if keystroke.key == "escape" && keystroke.modifiers == Modifiers::none() {
            self.recording = None;
            cx.notify();
            return;
        }
        let Some(key) = keybindings::from_keystroke(keystroke) else { return };
        if let Some(why) = keybindings::unusable(&key) {
            self.note = Some(format!("{} can't be a shortcut. {why}", keybindings::display(&key)).into());
            cx.notify();
            return;
        }
        self.recording = None;
        let mut taken = Vec::new();
        self.change(cx, |s| taken = keybindings::assign(&mut s.keybindings, id, &key));
        let shown = keybindings::display(&key);
        let mut note = match taken.first().and_then(|t| keybindings::command(t)) {
            Some(other) => format!("{shown} was taken from “{}”, which has no key now.", other.label),
            None => format!("{shown} is set."),
        };
        if keybindings::shadows_shell(&key) {
            note.push_str(&format!(" The terminal's shell no longer gets {shown}."));
        }
        self.note = Some(note.into());
        cx.notify();
    }

    // ---------- fonts ----------

    /// Show `kind`'s list, its current family picked, with the filter taking the keyboard.
    fn open_fonts(&mut self, kind: FontKind, window: &mut Window, cx: &mut Context<Self>) {
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder("Find a font"));
        let events = cx.subscribe(&filter, |this, _, event: &InputEvent, cx| {
            if let (InputEvent::Change, Some(fonts)) = (event, this.fonts.as_mut()) {
                fonts.row = 0;
                fonts.scroll.scroll_to_item(0, ScrollStrategy::Top);
                cx.notify();
            }
        });
        let settings = cx.try_global::<Settings>().cloned().unwrap_or_default();
        let row = kind.choices(cx).iter().position(|f| *f == kind.picked(&settings)).unwrap_or(0);
        let scroll = UniformListScrollHandle::new();
        scroll.scroll_to_item(row, ScrollStrategy::Center);
        filter.update(cx, |i, cx| i.focus(window, cx));
        self.recording = None;
        self.note = None;
        self.fonts = Some(FontPicker { kind, filter, row, scroll, _events: events });
        cx.notify();
    }

    /// Back to the rows, the font's row picked.
    fn close_fonts(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(fonts) = self.fonts.take() {
            self.pick(fonts.kind.row(), cx);
        }
        self.focus(window, cx);
        cx.notify();
    }

    /// The list's families for the filter's words; `None` is the default, listed while nothing
    /// is typed (or "default" is).
    fn font_entries(&self, cx: &mut App) -> Vec<Option<String>> {
        let Some(fonts) = &self.fonts else { return Vec::new() };
        let query = fonts.filter.read(cx).value().to_lowercase();
        let words: Vec<&str> = query.split_whitespace().collect();
        fonts
            .kind
            .choices(cx)
            .into_iter()
            .filter(|family| crate::fonts::matches(family.as_deref().unwrap_or("default"), &words))
            .collect()
    }

    fn move_font(&mut self, step: isize, cx: &mut Context<Self>) {
        let count = self.font_entries(cx).len();
        let Some(fonts) = self.fonts.as_mut() else { return };
        if count == 0 {
            return;
        }
        fonts.row = (fonts.row as isize + step).rem_euclid(count as isize) as usize;
        fonts.scroll.scroll_to_item(fonts.row, ScrollStrategy::Nearest);
        cx.notify();
    }

    fn use_picked_font(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((kind, row)) = self.fonts.as_ref().map(|f| (f.kind, f.row)) else { return };
        if let Some(family) = self.font_entries(cx).get(row).cloned() {
            self.use_font(kind, family, window, cx);
        }
    }

    fn use_font(&mut self, kind: FontKind, family: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        self.close_fonts(window, cx);
        self.set_font(kind, family, cx);
    }

    /// Left/Right on a font's row: the family before or after the one used, in the list's order.
    fn step_font(&mut self, kind: FontKind, step: isize, cx: &mut Context<Self>) {
        let settings = cx.try_global::<Settings>().cloned().unwrap_or_default();
        let choices = kind.choices(cx);
        let at = choices.iter().position(|f| *f == kind.picked(&settings)).unwrap_or(0) as isize;
        let next = (at + step).clamp(0, choices.len() as isize - 1) as usize;
        if next as isize != at {
            self.set_font(kind, choices[next].clone(), cx);
        }
    }

    fn set_font(&mut self, kind: FontKind, family: Option<String>, cx: &mut Context<Self>) {
        self.change(cx, |s| kind.set(s, family.clone()));
        let shown = family.clone().unwrap_or_else(|| format!("{} (default)", kind.default_name(cx)));
        let mut note = format!("{} is {shown}.", kind.label());
        if kind == FontKind::Ui && family.as_deref().is_some_and(|f| !crate::fonts::has_static_bold(f)) {
            note.push_str(" It has no bold face of its own, so bold text looks regular.");
        }
        self.note = Some(note.into());
        cx.notify();
    }

    /// The filter and the list, in place of the Appearance rows.
    fn font_list(&self, fonts: &FontPicker, cx: &mut Context<Self>) -> AnyElement {
        let entries = std::rc::Rc::new(self.font_entries(cx));
        let selected = fonts.row.min(entries.len().saturating_sub(1));
        let kind = fonts.kind;
        let settings = cx.try_global::<Settings>().cloned().unwrap_or_default();
        let current = kind.picked(&settings);
        let default_name = kind.default_name(cx);
        let theme = cx.theme();
        let (muted, hover, picked) = (theme.foreground.opacity(0.6), theme.accent.opacity(0.5), theme.accent);
        let view = cx.entity().downgrade();
        let list = {
            let entries = entries.clone();
            uniform_list("font-list", entries.len(), move |range, _, _| {
                range
                    .map(|ix| {
                        let family = entries[ix].clone();
                        let (view, clicked) = (view.clone(), family.clone());
                        let shown_in: SharedString = family.clone().map_or(default_name.clone(), SharedString::from);
                        let name = div()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_sm()
                            .font_family(shown_in.clone())
                            .child(shown_in);
                        h_flex()
                            .id(SharedString::from(format!("font-{}", family.as_deref().unwrap_or(""))))
                            .test_support()
                            .w_full()
                            .h(px(FONT_ROW_HEIGHT))
                            .px_2()
                            .gap_2()
                            .rounded_md()
                            .cursor_pointer()
                            .when(ix == selected, |el| el.bg(picked))
                            .hover(|el| el.bg(hover))
                            .on_click(move |_, window, cx| {
                                let _ = view.update(cx, |v, cx| v.use_font(kind, clicked.clone(), window, cx));
                            })
                            .when(family.is_none(), |el| {
                                el.child(div().flex_none().text_sm().child("Default"))
                                    .child(div().flex_none().text_sm().text_color(muted).child("·"))
                            })
                            .child(name)
                            .child(div().flex_1())
                            .when(family == current, |el| {
                                el.child(Icon::new(IconName::Check).small().text_color(muted).flex_none())
                            })
                    })
                    .collect()
            })
            .track_scroll(&fonts.scroll)
            .w_full()
            .h(px(FONT_LIST_HEIGHT))
        };
        v_flex()
            .h(px(BODY_HEIGHT))
            .gap_2()
            // The filter keeps the keyboard; Up and Down move through the list instead of its text.
            .capture_action(cx.listener(|this, _: &MoveUp, _, cx| {
                this.move_font(-1, cx);
                cx.stop_propagation();
            }))
            .capture_action(cx.listener(|this, _: &MoveDown, _, cx| {
                this.move_font(1, cx);
                cx.stop_propagation();
            }))
            .child(Input::new(&fonts.filter).cleanable(true))
            .map(|el| {
                if entries.is_empty() {
                    el.child(div().py_4().text_sm().text_color(muted).text_center().child("No fonts match."))
                } else {
                    el.child(list)
                }
            })
            .into_any_element()
    }

    // ---------- accounts ----------

    fn claude_account_id(&self, ix: usize, cx: &App) -> Option<String> {
        let workspace = self.workspace.upgrade()?;
        workspace.read(cx).accounts().accounts.get(ix).map(|a| a.id.clone())
    }

    fn open_account_editor(&mut self, editing_id: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let existing = editing_id
            .as_deref()
            .and_then(|id| self.workspace.upgrade().and_then(|w| w.read(cx).accounts().get(id).cloned()));
        let initial_name = existing.as_ref().map(|a| a.name.clone()).unwrap_or_default();
        let initial_dir = existing.as_ref().and_then(|a| a.config_dir.clone()).unwrap_or_default();
        let name = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("e.g. Personal, Work, Client");
            if !initial_name.is_empty() {
                input.set_value(initial_name, window, cx);
            }
            input
        });
        let config_dir = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("~/.claude-work (leave blank for ~/.claude)");
            if !initial_dir.is_empty() {
                input.set_value(initial_dir, window, cx);
            }
            input
        });
        name.update(cx, |i, cx| i.focus(window, cx));
        self.recording = None;
        self.fonts = None;
        self.note = None;
        self.account_editor = Some(AccountEditor { editing_id, name, config_dir, error: None });
        cx.notify();
    }

    fn close_account_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.account_editor = None;
        self.focus(window, cx);
        cx.notify();
    }

    fn toggle_account_editor_field(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.account_editor.as_ref() else { return };
        if editor.name.read(cx).focus_handle(cx).is_focused(window) {
            editor.config_dir.update(cx, |i, cx| i.focus(window, cx));
        } else {
            editor.name.update(cx, |i, cx| i.focus(window, cx));
        }
        cx.notify();
    }

    fn save_account_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.upgrade() else { return };
        let Some((editing_id, name, dir)) = self.account_editor.as_ref().map(|e| {
            (e.editing_id.clone(), e.name.read(cx).value().to_string(), e.config_dir.read(cx).value().to_string())
        }) else {
            return;
        };
        let config_dir = (!dir.trim().is_empty()).then_some(dir);
        let result = match editing_id {
            Some(id) => workspace.update(cx, |w, cx| w.update_account(&id, name.clone(), config_dir, cx)),
            None => workspace.update(cx, |w, cx| w.add_account(name.clone(), config_dir, cx).map(|_| ())),
        };
        match result {
            Ok(()) => {
                self.account_editor = None;
                self.note = Some(format!("Saved account “{}”.", name.trim()).into());
                self.focus(window, cx);
                cx.notify();
            }
            Err(err) => {
                if let Some(editor) = self.account_editor.as_mut() {
                    editor.error = Some(format!("{err:#}").into());
                }
                cx.notify();
            }
        }
    }

    fn remove_claude_account(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.upgrade() else { return };
        let name = workspace.read(cx).accounts().get(id).map(|a| a.name.clone()).unwrap_or_else(|| id.to_string());
        match workspace.update(cx, |w, cx| w.remove_account(id, cx)) {
            Ok(()) => {
                let count = self.rows(cx).len();
                if count > 0 {
                    self.row = self.row.min(count - 1);
                }
                self.note = Some(format!("Removed “{name}” from TJ (its folder on disk was not touched).").into());
            }
            Err(err) => {
                self.note = Some(format!("{err:#}").into());
            }
        }
        cx.notify();
    }

    fn confirm_claude_account(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.upgrade() else { return };
        let name = workspace.read(cx).accounts().get(id).map(|a| a.name.clone()).unwrap_or_else(|| id.to_string());
        match workspace.update(cx, |w, cx| w.confirm_account_identity(id, cx)) {
            Ok(()) => self.note = Some(format!("Confirmed the current login for “{name}”.").into()),
            Err(err) => self.note = Some(format!("{err:#}").into()),
        }
        cx.notify();
    }

    fn log_in_claude_account(&mut self, id: &str, logout_first: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.upgrade() else { return };
        match workspace.update(cx, |w, cx| w.log_in_claude_account(id, logout_first, window, cx)) {
            Ok(()) => {
                self.note = Some("Started Claude sign-in in the terminal. Click Recheck once signed in.".into());
            }
            Err(msg) => {
                self.note = Some(msg.into());
            }
        }
        cx.notify();
    }

    fn sign_in_tool(&mut self, agent: AgentKind, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.upgrade() else { return };
        match workspace.update(cx, |w, cx| w.sign_in_agent(agent, window, cx)) {
            Ok(()) => self.note = Some(format!("Opened {} in the terminal to sign in.", agent.label()).into()),
            Err(msg) => self.note = Some(msg.into()),
        }
        cx.notify();
    }

    fn install_codex_adapter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.upgrade() else { return };
        match workspace.update(cx, |w, cx| w.stage_terminal_command(CODEX_ACP_INSTALL_CMD, window, cx)) {
            Ok(()) => {
                self.note = Some(
                    "Placed the codex-acp install command in the terminal. Run it (plus `mise reshim` if using mise), then click Recheck."
                        .into(),
                );
            }
            Err(msg) => self.note = Some(msg.into()),
        }
        cx.notify();
    }

    fn recheck_accounts(&mut self, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.upgrade() else { return };
        workspace.update(cx, |w, cx| w.recheck_accounts(cx));
        let blocked = cx.try_global::<AccountGuard>().is_some_and(|g| g.claude.is_blocked());
        let codex_missing = workspace.read(cx).installed_tools().codex_adapter_missing();
        self.note = Some(
            if blocked {
                "Account conflict or mismatch still present; Claude remains paused."
            } else if codex_missing {
                "Claude accounts verified. Codex CLI found, but codex-acp is still not on PATH."
            } else {
                "Accounts and installed tools verified."
            }
            .into(),
        );
        cx.notify();
    }

    // ---------- pull request guidance ----------

    fn open_style_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let style = cx.try_global::<Settings>().and_then(|s| s.pull_request_style.clone());
        let text = cx.new(|cx| TextareaState::new(window, cx).auto_grow(12, 12));
        text.update(cx, |t, cx| {
            t.set_value(style.unwrap_or_else(|| crate::pr_draft::GUIDANCE.into()), window, cx);
            t.focus(window, cx);
        });
        self.note = None;
        self.style_editor = Some(text);
        cx.notify();
    }

    /// Back to the rows, without what was typed.
    fn close_style_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.style_editor = None;
        self.focus(window, cx);
        cx.notify();
    }

    /// Nothing, or TJ's own guidance, leaves it to TJ, also when a later version words it better.
    fn save_style_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = &self.style_editor else { return };
        let text = editor.read(cx).value().trim().to_string();
        let own = !text.is_empty() && text != crate::pr_draft::GUIDANCE;
        self.change(cx, |s| s.pull_request_style = own.then_some(text));
        self.close_style_editor(window, cx);
        self.note = Some(if own { "Saved your pull request guidance." } else { "Using TJ's own guidance." }.into());
    }

    fn reset_style_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(editor) = &self.style_editor {
            editor.update(cx, |t, cx| t.set_value(crate::pr_draft::GUIDANCE, window, cx));
        }
    }

    fn render_style_editor(&self, editor: &Entity<TextareaState>, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().foreground.opacity(0.6);
        type Act = fn(&mut SettingsView, &mut Window, &mut Context<SettingsView>);
        let button = |id: &'static str, label: &'static str, act: Act, cx: &mut Context<Self>| {
            Button::new(id).small().label(label).on_click(cx.listener(move |this, _, window, cx| act(this, window, cx)))
        };
        v_flex()
            .id("style-editor")
            .test_support()
            .h(px(BODY_HEIGHT))
            .gap_3()
            .p_2()
            .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child("Pull request guidance"))
            .child(div().text_xs().text_color(muted).child(
                "What the model is told about writing a pull request: sections, tone, length, an example. It's used in \
                 every project. A repository's own pull request template is followed as well.",
            ))
            .child(Textarea::new(editor))
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(button("style-reset", "Use TJ's own", Self::reset_style_editor, cx).ghost())
                    .child(button("style-cancel", "Cancel", Self::close_style_editor, cx).ghost())
                    .child(button("style-save", "Save", Self::save_style_editor, cx).primary()),
            )
            .into_any_element()
    }

    fn render_account_editor(&self, editor: &AccountEditor, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (muted, danger) = (theme.foreground.opacity(0.6), theme.danger);
        let title = if editor.editing_id.is_some() { "Edit Claude account" } else { "Add Claude account" };
        let save_label = if editor.editing_id.is_some() { "Save" } else { "Add account" };
        v_flex()
            .id("account-editor")
            .test_support()
            .h(px(BODY_HEIGHT))
            .gap_3()
            .p_2()
            .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(title))
            .child(
                v_flex()
                    .gap_1()
                    .child(div().text_xs().text_color(muted).child("Display name"))
                    .child(Input::new(&editor.name).cleanable(true)),
            )
            .child(
                v_flex()
                    .gap_1()
                    .child(div().text_xs().text_color(muted).child("Config directory (CLAUDE_CONFIG_DIR)"))
                    .child(Input::new(&editor.config_dir).cleanable(true))
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child("Leave blank for Claude's default ~/.claude, or use a separate folder like ~/.claude-work so two logins stay isolated."),
                    ),
            )
            .when_some(editor.error.clone(), |el, err| {
                el.child(div().text_xs().text_color(danger).child(err))
            })
            .child(
                h_flex()
                    .pt_2()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("account-editor-cancel")
                            .small()
                            .ghost()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, window, cx| this.close_account_editor(window, cx))),
                    )
                    .child(
                        Button::new("account-editor-save")
                            .small()
                            .primary()
                            .label(save_label)
                            .on_click(cx.listener(|this, _, window, cx| this.save_account_editor(window, cx))),
                    ),
            )
            .into_any_element()
    }

    fn clear_key(&mut self, cx: &mut Context<Self>) {
        if let Some(kind) = self.current(cx).and_then(RowKind::font) {
            self.set_font(kind, None, cx);
            return;
        }
        if let Some(RowKind::ClaudeAccount(ix)) = self.current(cx) {
            if let Some(id) = self.claude_account_id(ix, cx) {
                self.remove_claude_account(&id, cx);
            }
            return;
        }
        let Some(RowKind::Key(ix)) = self.current(cx) else { return };
        let command = &COMMANDS[ix];
        self.recording = None;
        self.change(cx, |s| keybindings::clear(&mut s.keybindings, command.id));
        self.note = Some(format!("“{}” has no key now.", command.label).into());
        cx.notify();
    }

    fn reset_key(&mut self, ix: usize, cx: &mut Context<Self>) {
        let command = &COMMANDS[ix];
        self.recording = None;
        let mut taken = Vec::new();
        self.change(cx, |s| taken = keybindings::reset(&mut s.keybindings, command.id));
        self.note = Some(
            match taken.first().and_then(|t| keybindings::command(t)) {
                Some(other) => format!("“{}” has its default key again, taken from “{}”.", command.label, other.label),
                None => format!("“{}” has its default key again.", command.label),
            }
            .into(),
        );
        cx.notify();
    }

    // ---------- tabs ----------

    fn pair_phone(&mut self, cx: &mut Context<Self>) {
        self.pick(RowKind::PairPhone, cx);
        let started = crate::remote::start_pairing().is_ok();
        cx.notify();
        if !started {
            return;
        }
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(std::time::Duration::from_millis(500)).await;
                if this.update(cx, |_, cx| cx.notify()).is_err() || !crate::remote::pairing_status().1 {
                    break;
                }
            }
        })
        .detach();
    }

    fn general(&self, picked: Option<RowKind>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let Some(workspace) = self.workspace.upgrade() else { return Vec::new() };
        let (options, current_default) = {
            let w = workspace.read(cx);
            (w.project_default_options(), w.effective_new_project_default(cx))
        };
        let current_label = options
            .iter()
            .find(|o| o.value == current_default)
            .map(|o| o.label.clone())
            .unwrap_or_else(|| current_default.agent.label().to_string());
        let view = cx.entity().downgrade();
        let default_control = Button::new("new-project-default")
            .small()
            .outline()
            .label(current_label)
            .icon(IconName::ChevronDown)
            .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
                let mut menu = menu.scrollable(true).max_h(px(320.));
                let mut section: Option<String> = None;
                for option in &options {
                    if section.as_deref() != Some(option.section.as_str()) {
                        if section.is_some() {
                            menu = menu.separator();
                        }
                        menu = menu.label(option.section.clone());
                        section = Some(option.section.clone());
                    }
                    let (view, value) = (view.clone(), option.value.clone());
                    menu = menu.item(
                        PopupMenuItem::new(option.label.clone()).checked(option.value == current_default).on_click(
                            move |_, _, cx| {
                                let value = value.clone();
                                let _ = view.update(cx, |v, cx| {
                                    v.pick(RowKind::NewProjectDefault, cx);
                                    let _ = v.workspace.update(cx, |w, cx| w.set_new_project_default(value, cx));
                                });
                            },
                        ),
                    );
                }
                menu
            })
            .into_any_element();
        let eighty_twenty = Switch::new("eighty-twenty")
            .checked(cx.try_global::<Settings>().is_none_or(|s| s.eighty_twenty))
            .on_change(cx.listener(|this, checked: &bool, _, cx| {
                let checked = *checked;
                this.pick(RowKind::EightyTwenty, cx);
                this.change(cx, |s| s.eighty_twenty = checked);
            }))
            .into_any_element();
        let phone_prompts = Switch::new("phone-prompts")
            .checked(cx.try_global::<Settings>().is_none_or(|s| s.phone_prompts))
            .on_change(cx.listener(|this, checked: &bool, _, cx| {
                let checked = *checked;
                this.pick(RowKind::PhonePrompts, cx);
                this.change(cx, |s| s.phone_prompts = checked);
            }))
            .into_any_element();
        let current_refresh =
            cx.try_global::<Settings>().map_or(Settings::DEFAULT_USAGE_REFRESH_MINUTES, |s| s.usage_refresh_minutes);
        let usage_refresh =
            h_flex().gap_1().flex_wrap().children(usage_refresh_choices(current_refresh).into_iter().map(|minutes| {
                let chosen = minutes == current_refresh;
                Button::new(SharedString::from(format!("usage-refresh-{minutes}")))
                    .small()
                    .label(usage_refresh_label(minutes))
                    .when(chosen, |b| b.primary())
                    .when(!chosen, |b| b.ghost())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.pick(RowKind::UsageRefresh, cx);
                        this.change(cx, |s| s.usage_refresh_minutes = minutes);
                    }))
            }));
        let (status, active) = crate::remote::pairing_status();
        let hint =
            [crate::relay::status(), status].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n");
        let mut rows = vec![
            self.row(
                RowKind::NewProjectDefault,
                picked,
                "Default for new projects",
                Some("The AI tool and account newly added projects start with. Existing projects keep theirs.".into()),
                default_control,
                cx,
            ),
            div()
                .px_2()
                .pt_1()
                .text_xs()
                .text_color(cx.theme().foreground.opacity(0.6))
                .child("Manage accounts and verify logins on the Accounts tab. Any project or thread can still override its tool and account from the prompt bar.")
                .into_any_element(),
            self.row(
                RowKind::EightyTwenty,
                picked,
                "80/20 summaries",
                Some("The agent ends finished work with its result, your next steps and any decision, shown as a card. New threads pick up a change.".into()),
                eighty_twenty,
                cx,
            ),
            self.row(
                RowKind::UsageRefresh,
                picked,
                "Refresh usage",
                Some("Automatically check an account's usage in the background once the saved reading is older than this. Off only refreshes during live turns or when you click ↻.".into()),
                usage_refresh.into_any_element(),
                cx,
            ),
            self.row(RowKind::PairPhone,picked,"Pair phone",Some(hint),
                Button::new("pair-phone").small().primary().label(if active{"New code"}else{"Start pairing"})
                    .on_click(cx.listener(|this,_,_,cx|this.pair_phone(cx))).into_any_element(),cx),
        ];
        if active && let Some(qr) = self.pairing_qr(cx) {
            rows.push(qr);
        }
        rows.push(self.row(
            RowKind::PhonePrompts,
            picked,
            "Answer password prompts on the phone",
            Some("Paired phones show sudo, pkexec, SSH and Vord prompts and can answer them. This computer tells you each time one does.".into()),
            phone_prompts,
            cx,
        ));
        rows
    }

    /// The QR code for the live pairing code, which the phone scans. Drawn black on white whatever
    /// the theme, as scanners expect.
    fn pairing_qr(&self, cx: &App) -> Option<AnyElement> {
        let (width, dark) = crate::remote::qr(&crate::remote::pairing_link()?)?;
        let module = 5.;
        let quiet = 4.;
        let side = px((width as f32 + 2. * quiet) * module);
        let qr = canvas(
            |_, _, _| {},
            move |bounds, _, window, _| {
                let origin = bounds.origin + point(px(quiet * module), px(quiet * module));
                for (i, _) in dark.iter().enumerate().filter(|(_, dark)| **dark) {
                    let at = point(px((i % width) as f32 * module), px((i / width) as f32 * module));
                    window.paint_quad(fill(Bounds::new(origin + at, size(px(module), px(module))), gpui_kit::black()));
                }
            },
        )
        .size_full();
        Some(
            h_flex()
                .px_2()
                .pt_2()
                .gap_4()
                .items_center()
                .child(div().flex_none().size(side).bg(gpui_kit::white()).rounded_md().child(qr))
                .child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().foreground.opacity(0.7))
                        .child("Scan with the phone's camera, or tap Scan QR code in TJ on the phone. You still confirm on the phone before it pairs."),
                )
                .into_any_element(),
        )
    }

    fn accounts(&self, picked: Option<RowKind>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let Some(workspace) = self.workspace.upgrade() else { return Vec::new() };
        let (accounts, home, tools) = {
            let w = workspace.read(cx);
            (w.accounts().clone(), w.home().to_path_buf(), w.installed_tools())
        };
        let other_agents = tools.account_tools();
        let audit = cx
            .try_global::<AccountGuard>()
            .map(|g| g.claude.clone())
            .unwrap_or_else(|| crate::accounts::audit_claude_accounts(&accounts, &home));
        let theme = cx.theme();
        let (muted, accent, primary, warning, danger) =
            (theme.foreground.opacity(0.6), theme.accent, theme.primary, theme.warning, theme.danger);
        let mono = theme.mono_font_family.clone();

        let mut children: Vec<AnyElement> = Vec::new();

        if let Some(reason) = &audit.block_reason {
            children.push(
                h_flex()
                    .id("settings-accounts-blocked-banner")
                    .test_support()
                    .gap_2()
                    .p_2()
                    .mb_1()
                    .rounded_md()
                    .items_center()
                    .bg(danger.opacity(0.12))
                    .border_1()
                    .border_color(danger.opacity(0.35))
                    .child(Icon::new(IconName::TriangleAlert).small().text_color(danger).flex_none())
                    .child(div().flex_1().min_w_0().text_xs().text_color(danger).child(reason.clone()))
                    .child(
                        Button::new("accounts-recheck-banner")
                            .xsmall()
                            .outline()
                            .label("Recheck")
                            .on_click(cx.listener(|this, _, _, cx| this.recheck_accounts(cx))),
                    )
                    .into_any_element(),
            );
        }

        children.push(
            h_flex()
                .px_2()
                .pt_1()
                .pb_1()
                .gap_2()
                .items_center()
                .child(div().flex_1().text_xs().font_weight(FontWeight::SEMIBOLD).text_color(muted).child("CLAUDE"))
                .child(
                    Button::new("accounts-recheck")
                        .xsmall()
                        .ghost()
                        .icon(IconName::RefreshCw)
                        .label("Recheck")
                        .tooltip("Re-read logins and installed tools (R)")
                        .on_click(cx.listener(|this, _, _, cx| this.recheck_accounts(cx))),
                )
                .into_any_element(),
        );
        children.push(
            div()
                .px_2()
                .pb_1()
                .text_xs()
                .text_color(muted)
                .child(
                    "Each account uses its own CLAUDE_CONFIG_DIR. If multiple accounts resolve to the same login \
                     or an account changes login unexpectedly, TJ pauses Claude until resolved.",
                )
                .into_any_element(),
        );

        let can_remove = accounts.accounts.len() > 1;
        for (ix, account) in accounts.accounts.iter().enumerate() {
            let status: Option<&AccountStatus> = audit.status(&account.id);
            let login = status.map(|s| s.login).unwrap_or(LoginState::LoggedOut);
            let detected = status.and_then(|s| s.detected.as_ref());
            let issues = status.map(|s| s.issues.as_slice()).unwrap_or(&[]);
            let has_dup = status.is_some_and(AccountStatus::has_duplicate);
            let has_mismatch = status.is_some_and(AccountStatus::has_mismatch);
            let dir_display = account.config_dir.clone().unwrap_or_else(|| tilde(&home.join(".claude"), &home));

            let (pill_text, pill_color) = if has_dup {
                ("Duplicate login".to_string(), danger)
            } else if has_mismatch {
                ("Login mismatch".to_string(), danger)
            } else {
                match login {
                    LoginState::LoggedIn => {
                        let text = match detected.and_then(|d| d.plan.as_deref()) {
                            Some(plan) => format!("Signed in · {}", crate::accounts::format_plan(plan)),
                            None => "Signed in".into(),
                        };
                        (text, primary)
                    }
                    LoginState::Expired => ("Expired".into(), warning),
                    LoginState::LoggedOut => ("Signed out".into(), muted),
                }
            };

            let identity_line = match detected {
                Some(id) => id.display_label(),
                None => "Not signed in".into(),
            };

            let id_login = account.id.clone();
            let id_confirm = account.id.clone();
            let id_edit = account.id.clone();
            let id_remove = account.id.clone();
            let row_kind = RowKind::ClaudeAccount(ix);
            let logout_first = login == LoginState::LoggedIn || has_dup || has_mismatch;
            let login_label = if logout_first { "Switch login" } else { "Sign in" };

            let controls = h_flex()
                .gap_1()
                .flex_none()
                .when(has_mismatch && !has_dup, |el| {
                    let id_confirm = id_confirm.clone();
                    el.child(
                        Button::new(SharedString::from(format!("account-confirm-{}", account.id)))
                            .xsmall()
                            .outline()
                            .label("Confirm")
                            .tooltip("Accept the current login for this account")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.pick(row_kind, cx);
                                this.confirm_claude_account(&id_confirm, cx);
                            })),
                    )
                })
                .child(
                    Button::new(SharedString::from(format!("account-login-{}", account.id)))
                        .xsmall()
                        .outline()
                        .label(login_label)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.pick(row_kind, cx);
                            this.log_in_claude_account(&id_login, logout_first, window, cx);
                        })),
                )
                .child(
                    Button::new(SharedString::from(format!("account-edit-{}", account.id)))
                        .xsmall()
                        .ghost()
                        .icon(IconName::Pencil)
                        .tooltip("Edit (Enter)")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.pick(row_kind, cx);
                            this.open_account_editor(Some(id_edit.clone()), window, cx);
                        })),
                )
                .when(can_remove, |el| {
                    let id_remove = id_remove.clone();
                    el.child(
                        Button::new(SharedString::from(format!("account-remove-{}", account.id)))
                            .xsmall()
                            .ghost()
                            .icon(IconName::Trash)
                            .tooltip("Remove from TJ (Backspace)")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.pick(row_kind, cx);
                                this.remove_claude_account(&id_remove, cx);
                            })),
                    )
                });

            children.push(
                h_flex()
                    .id(SharedString::from(format!("settings-account-{}", account.id)))
                    .test_support()
                    .gap_3()
                    .justify_between()
                    .items_start()
                    .px_2()
                    .py_2()
                    .rounded_md()
                    .when(picked == Some(row_kind), |el| el.bg(accent))
                    .on_click(cx.listener(move |this, _, _, cx| this.pick(row_kind, cx)))
                    .child(
                        v_flex()
                            .min_w_0()
                            .flex_1()
                            .gap_0p5()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(account.name.clone()))
                                    .child(
                                        div()
                                            .px_1p5()
                                            .py_0p5()
                                            .rounded_full()
                                            .bg(pill_color.opacity(0.14))
                                            .text_xs()
                                            .text_color(pill_color)
                                            .child(pill_text),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(identity_line)
                                    .child("·")
                                    .child(div().font_family(mono.clone()).child(dir_display)),
                            )
                            .children(
                                issues.iter().map(|issue| div().text_xs().text_color(danger).child(issue.summary())),
                            ),
                    )
                    .child(controls)
                    .into_any_element(),
            );
        }

        children.push(
            h_flex()
                .id("settings-add-claude-account")
                .test_support()
                .gap_2()
                .px_2()
                .py_1p5()
                .rounded_md()
                .items_center()
                .cursor_pointer()
                .when(picked == Some(RowKind::AddClaudeAccount), |el| el.bg(accent))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.pick(RowKind::AddClaudeAccount, cx);
                    this.open_account_editor(None, window, cx);
                }))
                .child(Icon::new(IconName::Plus).xsmall().text_color(primary))
                .child(div().text_sm().text_color(primary).child("Add Claude account…"))
                .into_any_element(),
        );

        if !other_agents.is_empty() {
            children.push(
                div()
                    .px_2()
                    .pt_3()
                    .pb_1()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(muted)
                    .child("OTHER AI TOOLS")
                    .into_any_element(),
            );
            for agent in other_agents {
                let row_kind = RowKind::ToolAccount(agent);
                if agent == AgentKind::Codex && tools.codex_adapter_missing() {
                    let controls = h_flex()
                        .gap_1()
                        .flex_none()
                        .child(
                            Button::new("tool-install-codex-acp")
                                .xsmall()
                                .outline()
                                .label("Install adapter…")
                                .tooltip(CODEX_ACP_INSTALL_CMD)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.pick(row_kind, cx);
                                    this.install_codex_adapter(window, cx);
                                })),
                        )
                        .child(Button::new("tool-signin-Codex").xsmall().outline().label("Sign in…").on_click(
                            cx.listener(move |this, _, window, cx| {
                                this.pick(row_kind, cx);
                                this.sign_in_tool(agent, window, cx);
                            }),
                        ));
                    children.push(
                        h_flex()
                            .id("settings-tool-codex-missing-adapter")
                            .debug_selector(|| "settings-tool-codex-missing-adapter".into())
                            .test_support()
                            .gap_3()
                            .justify_between()
                            .items_start()
                            .px_2()
                            .py_2()
                            .rounded_md()
                            .when(picked == Some(row_kind), |el| el.bg(accent))
                            .on_click(cx.listener(move |this, _, _, cx| this.pick(row_kind, cx)))
                            .child(
                                v_flex()
                                    .min_w_0()
                                    .flex_1()
                                    .gap_0p5()
                                    .child(
                                        h_flex()
                                            .gap_2()
                                            .items_center()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .child(agent.label()),
                                            )
                                            .child(
                                                div()
                                                    .px_1p5()
                                                    .py_0p5()
                                                    .rounded_full()
                                                    .bg(warning.opacity(0.14))
                                                    .text_xs()
                                                    .text_color(warning)
                                                    .child("Adapter missing"),
                                            ),
                                    )
                                    .child(
                                        div().text_xs().text_color(muted).child(
                                            "Codex CLI found (council & helpers work), but codex-acp is not on PATH. \
                                             Install @agentclientprotocol/codex-acp for Codex threads, then click Recheck.",
                                        ),
                                    ),
                            )
                            .child(controls)
                            .into_any_element(),
                    );
                } else {
                    let control = Button::new(SharedString::from(format!("tool-signin-{}", agent.label())))
                        .xsmall()
                        .outline()
                        .label("Sign in…")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.pick(row_kind, cx);
                            this.sign_in_tool(agent, window, cx);
                        }))
                        .into_any_element();
                    children.push(self.row(
                        row_kind,
                        picked,
                        agent.label(),
                        Some("Uses its own CLI sign-in (single account).".into()),
                        control,
                        cx,
                    ));
                }
            }
        }

        children
    }

    /// A row per background job, each with a menu of every model on every account.
    fn models(&self, picked: Option<RowKind>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let Some(workspace) = self.workspace.upgrade() else { return Vec::new() };
        let (options, accounts) = {
            let w = workspace.read(cx);
            (w.helper_options(), w.account_names())
        };
        let settings = cx.try_global::<Settings>().cloned().unwrap_or_default();
        let muted = cx.theme().foreground.opacity(0.6);
        let view = cx.entity().downgrade();
        let mut rows = vec![
            div()
                .px_2()
                .pb_1()
                .text_xs()
                .text_color(muted)
                .child(
                    "The jobs TJ runs in the background, each on a model of your choosing. A call counts against \
                     the limits of the account it runs on. Automatic uses Codex on Codex threads and Haiku elsewhere. \
                     Codex jobs use ephemeral read-only sessions. Antigravity runs in plan mode, and TJ deletes the \
                     conversation each one saves.",
                )
                .into_any_element(),
        ];
        for (ix, job) in Job::ALL.into_iter().enumerate() {
            let current = settings.helper(job);
            let (options, view) = (options.clone(), view.clone());
            let control = Button::new(SharedString::from(format!("helper-{}", job.id())))
                .small()
                .outline()
                .label(if current == crate::helper::Choice::default() {
                    "Automatic".to_string()
                } else {
                    crate::helper::describe(&current, &options, &accounts)
                })
                .icon(IconName::ChevronDown)
                .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
                    let mut menu = menu.scrollable(true).max_h(px(360.));
                    let mut section = None;
                    for option in &options {
                        if section != Some(&option.section) {
                            if section.is_some() {
                                menu = menu.separator();
                            }
                            menu = menu.label(option.section.clone());
                            section = Some(&option.section);
                        }
                        let (view, choice) = (view.clone(), option.choice.clone());
                        menu = menu.item(
                            PopupMenuItem::new(if option.choice == crate::helper::Choice::default() {
                                "Automatic".to_string()
                            } else {
                                option.name.clone()
                            })
                            .checked(option.choice == current)
                            .on_click(move |_, _, cx| {
                                let choice = choice.clone();
                                let _ = view.update(cx, |v, cx| {
                                    v.pick(RowKind::Helper(ix), cx);
                                    v.change(cx, |s| s.set_helper(job, choice));
                                });
                            }),
                        );
                    }
                    menu
                })
                .into_any_element();
            rows.push(self.row(RowKind::Helper(ix), picked, job.label(), Some(job.hint().into()), control, cx));
        }
        let own = settings.pull_request_style.is_some();
        let edit = Button::new("pull-request-style")
            .small()
            .outline()
            .label(if own { "Yours · Edit" } else { "TJ's own · Edit" })
            .on_click(cx.listener(|this, _, window, cx| {
                this.pick(RowKind::PullRequestStyle, cx);
                this.open_style_editor(window, cx);
            }))
            .into_any_element();
        rows.push(self.row(
            RowKind::PullRequestStyle,
            picked,
            "Pull request guidance",
            Some("How the drafts are written: sections, tone and length.".into()),
            edit,
            cx,
        ));
        rows
    }

    fn appearance(&self, picked: Option<RowKind>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let settings = cx.try_global::<Settings>().cloned().unwrap_or_default();
        let muted = cx.theme().foreground.opacity(0.6);
        let theme_name = self.workspace.upgrade().and_then(|w| crate::omarchy::theme_name(w.read(cx).home()));
        let glide = match settings.cursor_glide_ms {
            0 => "Off".to_string(),
            ms => format!("{ms} ms"),
        };
        let switch =
            |id: &'static str, checked: bool, row: RowKind, set: fn(&mut Settings, bool), cx: &mut Context<Self>| {
                Switch::new(id)
                    .checked(checked)
                    .on_change(cx.listener(move |this, checked: &bool, _, cx| {
                        let checked = *checked;
                        this.pick(row, cx);
                        this.change(cx, |s| set(s, checked));
                    }))
                    .into_any_element()
            };
        let slider = |value: String, state: &Entity<SliderState>, disabled: bool| {
            h_flex()
                .w(px(240.))
                .gap_3()
                .child(div().flex_1().child(Slider::new(state).disabled(disabled)))
                .child(div().w(px(48.)).text_sm().text_color(muted).text_right().child(value))
                .into_any_element()
        };
        let follow = switch(
            "follow-theme",
            settings.follow_omarchy_theme,
            RowKind::FollowTheme,
            |s, v| s.follow_omarchy_theme = v,
            cx,
        );
        let transparent = switch(
            "transparent-sidebar",
            settings.transparent_sidebar,
            RowKind::TransparentSidebar,
            |s, v| s.transparent_sidebar = v,
            cx,
        );
        let ui_font = self.font_control(FontKind::Ui, &settings, cx);
        let mono_font = self.font_control(FontKind::Mono, &settings, cx);
        vec![
            self.row(
                RowKind::FollowTheme,
                picked,
                "Follow Omarchy theme",
                Some(theme_name.unwrap_or_else(|| "No Omarchy theme found".into())),
                follow,
                cx,
            ),
            self.row(
                RowKind::UiFont,
                picked,
                FontKind::Ui.label(),
                Some("Menus, threads and everything that isn't code.".into()),
                ui_font,
                cx,
            ),
            self.row(
                RowKind::MonoFont,
                picked,
                FontKind::Mono.label(),
                Some("Code, tool output and the terminal.".into()),
                mono_font,
                cx,
            ),
            self.row(
                RowKind::TransparentSidebar,
                picked,
                "Transparent sidebar",
                Some("See the desktop through the sidebar and the top bar.".into()),
                transparent,
                cx,
            ),
            self.row(
                RowKind::Opacity,
                picked,
                "Sidebar opacity",
                Some("While the sidebar is transparent.".into()),
                slider(
                    format!("{:.0}%", settings.sidebar_opacity * 100.0),
                    &self.opacity_slider,
                    !settings.transparent_sidebar,
                ),
                cx,
            ),
            self.row(
                RowKind::CursorAnimation,
                picked,
                "Cursor animation",
                Some("How long the cursor takes to glide to a new place, in the terminal and text fields.".into()),
                slider(glide, &self.glide_slider, false),
                cx,
            ),
        ]
    }

    /// A font row's control: the family used, drawn in itself, and buttons to change it or
    /// give back the default.
    fn font_control(&self, kind: FontKind, settings: &Settings, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().foreground.opacity(0.6);
        let family = kind.picked(settings);
        let name: SharedString = family.clone().map_or_else(|| kind.default_name(cx), SharedString::from);
        let row = kind.row();
        h_flex()
            .gap_1()
            .child(
                div()
                    .max_w(px(220.))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_sm()
                    .font_family(name.clone())
                    .child(name),
            )
            .when(family.is_none(), |el| el.child(div().text_xs().text_color(muted).child("Default")))
            .child(
                Button::new(SharedString::from(format!("change-font-{kind:?}")))
                    .ghost()
                    .xsmall()
                    .icon(IconName::Pencil)
                    .tooltip("Change (Enter)")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.pick(row, cx);
                        this.open_fonts(kind, window, cx);
                    })),
            )
            .when(family.is_some(), |el| {
                el.child(
                    Button::new(SharedString::from(format!("reset-font-{kind:?}")))
                        .ghost()
                        .xsmall()
                        .icon(IconName::Undo2)
                        .tooltip("Use the default (Backspace)")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.pick(row, cx);
                            this.set_font(kind, None, cx);
                        })),
                )
            })
            .into_any_element()
    }

    fn keybindings(&self, picked: Option<RowKind>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let overrides = cx.try_global::<Settings>().map(|s| s.keybindings.clone()).unwrap_or_default();
        let theme = cx.theme();
        let (muted, chip_bg, border) = (theme.foreground.opacity(0.6), theme.secondary, theme.border);
        let mut children = Vec::new();
        for group in Group::ALL {
            children.push(
                div()
                    .px_2()
                    .pt_3()
                    .pb_1()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(muted)
                    .child(group.title())
                    .into_any_element(),
            );
            for (ix, command) in COMMANDS.iter().enumerate().filter(|(_, c)| c.group == group) {
                let keys = command.keys(&overrides);
                let recording = self.recording == Some(command.id);
                let chip = |text: String| {
                    div()
                        .px_1p5()
                        .py_0p5()
                        .rounded_sm()
                        .border_1()
                        .border_color(border)
                        .bg(chip_bg)
                        .text_xs()
                        .font_family(cx.theme().mono_font_family.clone())
                        .child(text)
                };
                let shown: AnyElement = if recording {
                    div()
                        .text_xs()
                        .text_color(cx.theme().primary)
                        .child("Press a key… (Esc cancels)")
                        .into_any_element()
                } else if keys.is_empty() {
                    div().text_xs().text_color(muted).child("None").into_any_element()
                } else {
                    h_flex().gap_1().children(keys.iter().map(|k| chip(keybindings::display(k)))).into_any_element()
                };
                let id = command.id;
                let control = h_flex()
                    .gap_1()
                    .child(shown)
                    .child(
                        Button::new(SharedString::from(format!("change-key-{id}")))
                            .ghost()
                            .xsmall()
                            .icon(IconName::Pencil)
                            .tooltip("Change (Enter)")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.pick(RowKind::Key(ix), cx);
                                this.start_recording(id, cx);
                            })),
                    )
                    .when(!command.is_default(&overrides), |el| {
                        el.child(
                            Button::new(SharedString::from(format!("reset-key-{id}")))
                                .ghost()
                                .xsmall()
                                .icon(IconName::Undo2)
                                .tooltip("Reset to default (R)")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.pick(RowKind::Key(ix), cx);
                                    this.reset_key(ix, cx);
                                })),
                        )
                    })
                    .into_any_element();
                children.push(self.row(RowKind::Key(ix), picked, command.label, None, control, cx));
            }
        }
        children
    }

    fn about(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        static ICON: LazyLock<Arc<Image>> = LazyLock::new(|| {
            Arc::new(Image::from_bytes(ImageFormat::Png, include_bytes!("../data/icons/tj-128.png").to_vec()))
        });
        let muted = cx.theme().foreground.opacity(0.6);
        let Some(workspace) = self.workspace.upgrade() else { return Vec::new() };
        let (paths, home) = {
            let w = workspace.read(cx);
            (w.paths().clone(), w.home().to_path_buf())
        };
        let theme_name = crate::omarchy::theme_name(&home);
        let file =
            |label: &'static str, path: &Path| {
                h_flex().gap_3().text_sm().child(div().w(px(110.)).flex_none().text_color(muted).child(label)).child(
                    div().min_w_0().overflow_hidden().text_ellipsis().whitespace_nowrap().child(tilde(path, &home)),
                )
            };
        vec![
            h_flex()
                .gap_4()
                .p_2()
                .child(img(ICON.clone()).size(px(72.)).flex_none())
                .child(
                    v_flex()
                        .gap_1()
                        .child(div().text_xl().font_weight(FontWeight::BOLD).child("TJ"))
                        .child(div().text_sm().text_color(muted).child(match crate::update::short_sha() {
                            Some(sha) => format!("Version {} ({sha})", env!("CARGO_PKG_VERSION")),
                            None => format!("Version {}", env!("CARGO_PKG_VERSION")),
                        }))
                        .child(div().text_sm().child("A native GUI for coding agents, built in Rust on gpui."))
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child("Named after Tony Jay, who voiced Judge Claude Frollo."),
                        ),
                )
                .into_any_element(),
            v_flex()
                .gap_1p5()
                .p_2()
                .pt_4()
                .child(div().text_xs().font_weight(FontWeight::SEMIBOLD).text_color(muted).child("Files"))
                .child(file("Settings", &paths.config_dir.join("settings.toml")))
                .child(file("Accounts", &paths.accounts_file()))
                .child(file("Projects", &paths.projects_dir()))
                .child(file("This machine", &paths.local_file()))
                .child(file("Threads", &paths.data_dir))
                .child(
                    h_flex()
                        .gap_3()
                        .text_sm()
                        .pt_2()
                        .child(div().w(px(110.)).flex_none().text_color(muted).child("Omarchy theme"))
                        .child(theme_name.unwrap_or_else(|| "None found".into())),
                )
                .into_any_element(),
        ]
    }

    /// A row that can be picked: its label (and hint) on the left, its control on the right.
    fn row(
        &self,
        kind: RowKind,
        picked: Option<RowKind>,
        label: &'static str,
        hint: Option<String>,
        control: AnyElement,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let (muted, accent) = (theme.foreground.opacity(0.6), theme.accent);
        let id = match kind {
            RowKind::Key(ix) => SharedString::from(format!("settings-row-{}", COMMANDS[ix].id)),
            other => SharedString::from(format!("settings-row-{other:?}")),
        };
        h_flex()
            .id(id)
            .test_support()
            .gap_4()
            .justify_between()
            .px_2()
            .py_1p5()
            .rounded_md()
            .when(picked == Some(kind), |el| el.bg(accent))
            .on_click(cx.listener(move |this, _, _, cx| this.pick(kind, cx)))
            .child(
                v_flex()
                    .min_w_0()
                    .flex_1()
                    .child(div().text_sm().child(label))
                    .children(hint.map(|h| div().text_xs().text_color(muted).child(h))),
            )
            .child(div().flex_none().child(control))
            .into_any_element()
    }
}

/// The preset refresh thresholds, plus `current` in sorted order if hand-edited in `settings.toml`.
fn usage_refresh_choices(current: u32) -> Vec<u32> {
    let mut choices = Settings::USAGE_REFRESH_CHOICES.to_vec();
    if !choices.contains(&current) {
        choices.push(current);
        choices.sort_unstable();
    }
    choices
}

fn usage_refresh_label(minutes: u32) -> String {
    match minutes {
        0 => "Off".into(),
        m if m % 60 == 0 => format!("{}h", m / 60),
        m => format!("{m}m"),
    }
}

/// `path` with the home folder written `~`.
fn tilde(path: &Path, home: &Path) -> String {
    match path.strip_prefix(home) {
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

impl Focusable for SettingsView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for SettingsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let picked = self.current(cx);
        let muted = cx.theme().foreground.opacity(0.6);
        let font_list = self.fonts.as_ref().map(|fonts| self.font_list(fonts, cx));
        let subform = self.account_editor.as_ref().map(|editor| self.render_account_editor(editor, cx));
        let subform = subform.or(self.style_editor.as_ref().map(|editor| self.render_style_editor(editor, cx)));
        let has_subview = font_list.is_some() || subform.is_some();
        let body = match self.tab {
            SettingsTab::General => self.general(picked, cx),
            SettingsTab::Accounts => self.accounts(picked, cx),
            SettingsTab::Models => self.models(picked, cx),
            SettingsTab::Appearance => self.appearance(picked, cx),
            SettingsTab::Keybindings => self.keybindings(picked, cx),
            SettingsTab::About => self.about(cx),
        };
        let hint = match self.tab {
            _ if font_list.is_some() => "Type to filter · ↑↓ pick · Enter uses it · Esc goes back",
            _ if self.style_editor.is_some() => "Ctrl+Enter saves · Alt+R brings TJ's own back · Esc cancels",
            _ if subform.is_some() => "Tab switches field · Enter saves · Esc cancels",
            SettingsTab::Accounts => {
                "↑↓ pick · Enter edits or adds · Backspace removes · R rechecks logins & tools · Ctrl+PgUp/PgDn tabs · Esc closes"
            }
            SettingsTab::Keybindings => {
                "↑↓ pick · Enter records a key · Backspace removes it · R resets · Ctrl+PgUp/PgDn tabs · Esc closes"
            }
            SettingsTab::About => "Ctrl+PgUp/PgDn tabs · Esc closes",
            SettingsTab::Appearance => {
                "↑↓ pick · Enter or ←→ changes · Backspace gives a font its default · Ctrl+PgUp/PgDn tabs · Esc closes"
            }
            _ => "↑↓ pick · Enter or ←→ changes · Ctrl+PgUp/PgDn tabs · Esc closes",
        };
        let view = cx.entity().downgrade();
        v_flex()
            // Not while a font list or account form shows: their inputs take every key.
            .when(!has_subview, |el| el.key_context(CONTEXT))
            .track_focus(&self.focus)
            .gap_2()
            .on_action(cx.listener(|this, _: &Up, _, cx| this.step_row(-1, cx)))
            .on_action(cx.listener(|this, _: &Down, _, cx| this.step_row(1, cx)))
            .on_action(cx.listener(|this, _: &Left, window, cx| this.horizontal(-1., window, cx)))
            .on_action(cx.listener(|this, _: &Right, window, cx| this.horizontal(1., window, cx)))
            .on_action(cx.listener(|this, _: &Activate, window, cx| this.activate(window, cx)))
            .on_action(cx.listener(|this, _: &Clear, _, cx| this.clear_key(cx)))
            .on_action(cx.listener(|this, _: &Reset, _, cx| {
                if this.tab == SettingsTab::Accounts {
                    this.recheck_accounts(cx);
                } else if let Some(RowKind::Key(ix)) = this.current(cx) {
                    this.reset_key(ix, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &NextTab, _, cx| this.step_tab(1, cx)))
            .on_action(cx.listener(|this, _: &PreviousTab, _, cx| this.step_tab(-1, cx)))
            .child(
                TabBar::new("settings-tabs")
                    .underline()
                    .selected_index(self.tab.index())
                    .on_click(move |ix: &usize, window, cx| {
                        let _ = view.update(cx, |v, cx| {
                            v.select_tab(SettingsTab::ALL[*ix], cx);
                            v.focus(window, cx);
                        });
                    })
                    .children(SettingsTab::ALL.iter().map(|t| Tab::new().label(t.title()))),
            )
            .map(|el| match (font_list, subform) {
                (Some(list), _) => el.child(list),
                (_, Some(form)) => el.child(form),
                (None, None) => el.child(
                    // The rows are its own children, so scrolling to a picked row finds it.
                    v_flex()
                        .id("settings-body")
                        .h(px(BODY_HEIGHT))
                        .gap_0p5()
                        .overflow_y_scroll()
                        .track_scroll(&self.scroll)
                        .children(body),
                ),
            })
            .when_some(self.note.clone(), |el, note| {
                el.child(
                    h_flex().gap_1().text_xs().child(Icon::new(IconName::Info).xsmall().text_color(muted)).child(note),
                )
            })
            .child(div().text_xs().text_color(muted).child(hint))
    }
}
