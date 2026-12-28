//! Ecosystems in the workspace: the sidebar's groups, each one's page, and the dialog that names
//! one and picks its projects. The model is [`crate::ecosystem`].

use std::collections::HashMap;

use gpui_kit::{
    assets::IconName,
    base::{h_flex, v_flex},
    component::{
        ActiveTheme as _, Icon, Sizable as _, WindowExt as _,
        button::{Button, ButtonVariant, ButtonVariants as _},
        checkbox::Checkbox,
        input::{Input, InputEvent, InputState, MoveDown, MoveUp},
        menu::{ContextMenuExt as _, PopupMenu, PopupMenuItem},
    },
    prelude::FluentBuilder as _,
    *,
};

use super::{Checkout, Workspace};
use crate::changes::{ProjectChanges, ReviewView, Summarizer};
use crate::ecosystem::{EcosystemStore, Member};
use crate::ecosystem_view::{EcosystemEvent, EcosystemView};
use crate::store::Project;

impl Workspace {
    /// The ecosystem of a sidebar group: the one any of its checkouts' projects is in.
    pub(super) fn group_ecosystem(&self, trees: &[Checkout]) -> Option<&str> {
        trees.iter().find_map(|tree| {
            let project = self.state.projects.iter().find(|p| p.path == tree.path)?;
            self.ecosystem_of.get(&project.id).map(String::as_str)
        })
    }

    /// Put an ecosystem's groups together, where the first of them is.
    pub(super) fn gather_ecosystems<'a>(
        &self,
        groups: Vec<(&'a Project, Vec<Checkout>)>,
    ) -> Vec<(&'a Project, Vec<Checkout>)> {
        if self.ecosystem_of.is_empty() {
            return groups;
        }
        let mut first: HashMap<String, usize> = HashMap::new();
        let mut keyed: Vec<(usize, (&Project, Vec<Checkout>))> = Vec::with_capacity(groups.len());
        for (ix, group) in groups.into_iter().enumerate() {
            let at = match self.group_ecosystem(&group.1) {
                Some(id) => *first.entry(id.to_string()).or_insert(ix),
                None => ix,
            };
            keyed.push((at, group));
        }
        keyed.sort_by_key(|(at, _)| *at);
        keyed.into_iter().map(|(_, group)| group).collect()
    }

    /// Keep who's in which ecosystem in step with the files.
    pub(super) fn sync_ecosystems(&mut self, cx: &mut Context<Self>) {
        let store = self.ecosystems.read(cx);
        self.ecosystem_of = self
            .state
            .projects
            .iter()
            .chain(&self.state.hidden)
            .filter_map(|p| Some((p.id.clone(), store.of(&p.id)?.0.to_string())))
            .collect();
        cx.notify();
    }

    /// The ecosystem a project, or the repository it's a worktree of, is in.
    pub(super) fn ecosystem_for(&self, project_id: &str) -> Option<String> {
        if let Some(id) = self.ecosystem_of.get(project_id) {
            return Some(id.clone());
        }
        if self.ecosystem_of.is_empty() {
            return None;
        }
        let path = &self.state.project(project_id)?.path;
        self.sidebar_groups()
            .iter()
            .find(|(_, trees)| trees.iter().any(|t| t.path == *path))
            .and_then(|(_, trees)| self.group_ecosystem(trees))
            .map(str::to_string)
    }

    /// The page of a project's ecosystem, made when first needed.
    pub(super) fn ecosystem_page(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<EcosystemView> {
        if let Some(view) = self.ecosystem_views.get(id) {
            return view.clone();
        }
        let (store, workspace, offline) = (self.ecosystems.clone(), cx.entity().downgrade(), self.no_summaries);
        let view = cx.new(|cx| EcosystemView::new(store, workspace, id.to_string(), offline, cx));
        let ecosystem = id.to_string();
        self._subscriptions.push(cx.subscribe_in(&view, window, move |this, _, event: &EcosystemEvent, window, cx| {
            match event {
                EcosystemEvent::OpenProject(id) => this.open_project(id, window, cx),
                EcosystemEvent::OpenPr { project, number } => {
                    this.open_project(project, window, cx);
                    this.open_github(window, cx);
                    if let Some(github) = this.githubs.get(project).cloned() {
                        github.update(cx, |g, cx| g.show_created(*number, cx));
                    }
                }
                EcosystemEvent::Diff { change, title, patch } => {
                    this.open_change_set_diff(change, title, patch, window, cx)
                }
                EcosystemEvent::Edit => this.open_ecosystem_dialog(Some(ecosystem.clone()), None, window, cx),
                EcosystemEvent::DeleteChangeSet(change) => {
                    this.confirm_delete_change_set(ecosystem.clone(), change.clone(), window, cx)
                }
            }
        }));
        self.ecosystem_views.insert(id.to_string(), view.clone());
        view
    }

    /// Show an ecosystem's page, in the tabs of the project on show if it's one of its own, else
    /// in those of its project used last.
    pub(super) fn open_ecosystem(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.close_hover_overlay(cx);
        let active = self.active_project_id().filter(|p| self.ecosystem_for(p).as_deref() == Some(id));
        let project = match active {
            Some(project) => project,
            None => {
                let used_last =
                    self.state.projects.iter().find(|p| self.ecosystem_of.get(&p.id).is_some_and(|e| e == id));
                let Some(project) = used_last.map(|p| p.id.clone()) else { return };
                self.open_project(&project, window, cx);
                project
            }
        };
        let view = self.ecosystem_page(id, window, cx);
        if let Some(panes) = self.project_panes(&project, None, window, cx) {
            panes.update(cx, |p, cx| p.show_ecosystem(view, window, cx));
        }
        self.sync_github_polling(cx);
        cx.notify();
    }

    /// The ecosystem of the project on show; one that's in none starts one.
    pub(super) fn open_ecosystem_here(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(project) = self.active_project_id() else { return };
        match self.ecosystem_for(&project) {
            Some(id) => self.open_ecosystem(&id, window, cx),
            None => self.open_ecosystem_dialog(None, Some(project), window, cx),
        }
    }

    /// Which page is on screen in a focused window reads its repositories again now and then.
    pub(super) fn sync_ecosystem_polling(&self, cx: &mut App) {
        let shown = self
            .active_project_id()
            .filter(|_| self.window_active)
            .and_then(|project| self.panes.get(&project)?.read(cx).ecosystem_on_screen())
            .map(|view| view.entity_id());
        for view in self.ecosystem_views.values() {
            view.update(cx, |v, cx| v.set_visible(shown == Some(view.entity_id()), cx));
        }
    }

    /// The model that sums up a change set, picked in settings with the other change summaries.
    pub(crate) fn change_summary_target(&self, cx: &App) -> Option<crate::helper::Target> {
        let (agent, dir) = self.review_account(cx);
        match self.review_summarizer(agent, dir, cx) {
            Summarizer::Model(target) => Some(target),
            Summarizer::Off => None,
        }
    }

    /// Every repository's changes in one review, a file at a time, each with its summary.
    fn open_change_set_diff(
        &mut self,
        change: &str,
        title: &str,
        patch: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = format!("change-set#{change}");
        let changes = match self.pr_changes.get(&key) {
            Some(changes) => {
                changes.update(cx, |c, cx| c.set_patch(patch, cx));
                changes.clone()
            }
            None => {
                // Not in one of the repositories: its files are from several.
                let changes = cx.new(|cx| ProjectChanges::from_fixed_patch(self.home.clone(), patch, cx));
                self.pr_changes.insert(key, changes.clone());
                changes
            }
        };
        let (agent, dir) = self.review_account(cx);
        let summarizer = self.review_summarizer(agent, dir, cx);
        changes.update(cx, |c, cx| {
            // One file at a time, so only the one on show is summarized.
            let first = c.focus.clone().filter(|p| c.changes.files.iter().any(|f| f.path == *p));
            let first = first.or_else(|| c.changes.files.first().map(|f| f.path.clone()));
            c.set_focus(first, cx);
            c.set_auto_summarize(Some((summarizer, vec![title.to_string()])), cx);
        });
        let view = cx.new(|cx| ReviewView::with_navigator(changes, self.no_summaries, cx));
        Self::open_diff_dialog(view, title.to_string().into(), window, cx);
    }

    fn confirm_delete_change_set(
        &mut self,
        ecosystem: String,
        change: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(title) =
            self.ecosystems.read(cx).get(&ecosystem).and_then(|e| e.change(&change)).map(|c| c.title.clone())
        else {
            return;
        };
        let store = self.ecosystems.downgrade();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let (store, ecosystem, change) = (store.clone(), ecosystem.clone(), change.clone());
            alert
                .confirm()
                .title(format!("Delete “{title}”?"))
                .description("Its steps and summary are deleted. The pull requests themselves are not touched.")
                .ok_text("Delete")
                .ok_variant(ButtonVariant::Danger)
                .on_ok(move |_, _, cx| {
                    let _ = store.update(cx, |s, cx| s.edit(&ecosystem, |e| e.changes.retain(|c| c.id != change), cx));
                    true
                })
        });
    }

    pub(super) fn confirm_delete_ecosystem(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        self.close_hover_overlay(cx);
        let Some(eco) = self.ecosystems.read(cx).get(&id) else { return };
        let (name, changes) = (eco.name.clone(), eco.changes.len());
        let lost = match changes {
            0 => String::new(),
            1 => "Its change set is deleted. ".into(),
            n => format!("Its {n} change sets are deleted. "),
        };
        let store = self.ecosystems.downgrade();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let (store, id) = (store.clone(), id.clone());
            alert
                .confirm()
                .title(format!("Delete the {name} ecosystem?"))
                .description(format!("{lost}Its projects stay in TJ, and nothing on GitHub or on disk is touched."))
                .ok_text("Delete")
                .ok_variant(ButtonVariant::Danger)
                .on_ok(move |_, _, cx| {
                    let _ = store.update(cx, |s, cx| s.delete(&id, cx));
                    true
                })
        });
    }

    /// The ecosystem items of a project's right-click menu.
    pub(super) fn ecosystem_items(&self, menu: PopupMenu, project: &str, workspace: &Entity<Self>) -> PopupMenu {
        let owner = workspace.clone();
        match self.ecosystem_for(project) {
            Some(id) => menu.item(
                PopupMenuItem::new("Open ecosystem")
                    .on_click(move |_, window, cx| owner.update(cx, |w, cx| w.open_ecosystem(&id, window, cx))),
            ),
            None => {
                let project = project.to_string();
                menu.item(PopupMenuItem::new("New ecosystem…").on_click(move |_, window, cx| {
                    owner.update(cx, |w, cx| w.open_ecosystem_dialog(None, Some(project.clone()), window, cx))
                }))
            }
        }
    }

    /// An ecosystem's line in the sidebar, over its projects. A click opens its page, and the
    /// chevron folds it to this line, which then says what its sessions are up to.
    pub(super) fn ecosystem_header(
        &self,
        id: &str,
        folded: bool,
        groups: &[(&Project, Vec<Checkout>)],
        color: Hsla,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let eco = self.ecosystems.read(cx).get(id)?;
        let going = eco.changes.iter().filter(|c| c.finished.is_none()).count();
        let summary = folded.then(|| self.folded_summary(id, groups, cx));
        // The project on show is inside.
        let here = folded && self.folded_here.as_deref() == Some(id);
        let kept_open = self.state.open_ecosystems.contains(id);
        let fold = id.to_string();
        let chevron = Button::new(SharedString::from(format!("fold-ecosystem-{id}")))
            .ghost()
            .xsmall()
            .icon(if folded { IconName::ChevronRight } else { IconName::ChevronDown })
            .tooltip(if folded { "Show its projects" } else { "Fold to one line" })
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.fold_ecosystem(&fold, !folded, cx)
            }));
        let selected_bg = cx.theme().selection;
        let (workspace, open, id) = (cx.entity(), id.to_string(), id.to_string());
        let header = h_flex()
            .id(SharedString::from(format!("ecosystem-{id}")))
            .test_support()
            .px_4()
            .pt_2()
            .pb_1()
            .gap_2()
            .cursor_pointer()
            .text_color(color)
            .when(here, |el| el.bg(selected_bg))
            .child(chevron)
            .child(Icon::new(IconName::Workflow).small())
            .child(
                div().flex_1().min_w_0().truncate().text_sm().font_weight(FontWeight::SEMIBOLD).child(eco.name.clone()),
            )
            .children(summary)
            .when(!folded && going > 0, |el| {
                let sets = if going == 1 { "change set" } else { "change sets" };
                el.child(div().flex_none().text_xs().opacity(0.7).child(format!("{going} {sets}")))
            })
            .on_click(cx.listener(move |this, _, window, cx| this.open_ecosystem(&open, window, cx)))
            .context_menu(move |menu, window, menu_cx| {
                let entity = menu_cx.entity();
                workspace.update(menu_cx, |w, cx| w.watch_sidebar_menu(&entity, window, cx));
                let (w1, w2, w3, w4) = (workspace.clone(), workspace.clone(), workspace.clone(), workspace.clone());
                let (i1, i2, i3, i4) = (id.clone(), id.clone(), id.clone(), id.clone());
                menu.item(
                    PopupMenuItem::new("Open")
                        .on_click(move |_, window, cx| w1.update(cx, |w, cx| w.open_ecosystem(&i1, window, cx))),
                )
                .item(PopupMenuItem::new("Edit…").on_click(move |_, window, cx| {
                    w2.update(cx, |w, cx| w.open_ecosystem_dialog(Some(i2.clone()), None, window, cx))
                }))
                .item(
                    PopupMenuItem::new("Keep open in the sidebar")
                        .checked(kept_open)
                        .on_click(move |_, _, cx| w4.update(cx, |w, cx| w.keep_ecosystem_open(&i4, !kept_open, cx))),
                )
                .separator()
                .item(PopupMenuItem::new("Delete ecosystem…").on_click(move |_, window, cx| {
                    w3.update(cx, |w, cx| w.confirm_delete_ecosystem(i3.clone(), window, cx))
                }))
            });
        Some(header.into_any_element())
    }

    /// Name an ecosystem and pick its projects: a new one, with `start` picked, or an existing one.
    pub(super) fn open_ecosystem_dialog(
        &mut self,
        id: Option<String>,
        start: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_hover_overlay(cx);
        let store = self.ecosystems.read(cx);
        let eco = id.as_deref().and_then(|id| store.get(id)).cloned();
        if id.is_some() && eco.is_none() {
            return;
        }
        let eco = eco.unwrap_or_default();
        // A repository once, by its main checkout, unless a worktree of it is what's picked.
        let mut rows: Vec<Candidate> = self
            .sidebar_groups()
            .iter()
            .map(|(header, trees)| {
                let picked = trees
                    .iter()
                    .filter_map(|t| self.state.projects.iter().find(|p| p.path == t.path))
                    .find(|p| eco.has(&p.id))
                    .unwrap_or(header);
                let other = store.of(&picked.id).filter(|(of, _)| Some(*of) != id.as_deref());
                let is_start = start.as_ref().is_some_and(|start| {
                    self.state.project(start).is_some_and(|p| trees.iter().any(|t| t.path == p.path))
                });
                Candidate {
                    project: picked.id.clone(),
                    name: picked.name.clone(),
                    place: super::display_path(&picked.path, &self.home),
                    other: other.map(|(_, e)| e.name.clone()),
                    picked: eco.has(&picked.id) || is_start,
                    role: String::new(),
                }
            })
            .collect();
        // Those in it first, in its order; ones not on this machine are kept without a row.
        for candidate in &mut rows {
            if let Some(member) = eco.members.iter().find(|m| m.project == candidate.project) {
                candidate.role = member.role.clone();
            }
        }
        let place = |c: &Candidate| eco.members.iter().position(|m| m.project == c.project).unwrap_or(usize::MAX);
        rows.sort_by_key(|c| (!c.picked, place(c)));
        let missing: Vec<Member> =
            eco.members.iter().filter(|m| !rows.iter().any(|c| c.project == m.project)).cloned().collect();
        let name = match (&id, rows.first()) {
            (None, Some(first)) if first.picked => first.name.clone(),
            _ => eco.name.clone(),
        };

        let store = self.ecosystems.clone();
        let owner = cx.entity().downgrade();
        let title = if id.is_some() { "Edit ecosystem" } else { "New ecosystem" };
        let view = cx.new(|cx| EcosystemDialog::new(owner, store, id, name, rows, missing, window, cx));
        let shown = view.clone();
        window.open_dialog(cx, move |dialog, window, _| {
            dialog
                .w((window.viewport_size().width * 0.9).min(px(680.)))
                .title(title)
                .overlay_closable(false)
                .on_ok(|_, _, _| false)
                .child(shown.clone())
        });
        // After opening, which takes the focus.
        view.update(cx, |v, cx| v.name.update(cx, |i, cx| i.focus(window, cx)));
    }
}

/// A repository that can be in the ecosystem.
#[derive(Clone, Debug)]
struct Candidate {
    project: String,
    name: String,
    place: String,
    /// The other ecosystem it's in, which it would leave.
    other: Option<String>,
    picked: bool,
    role: String,
}

struct EcosystemDialog {
    owner: WeakEntity<Workspace>,
    store: Entity<EcosystemStore>,
    id: Option<String>,
    name: Entity<InputState>,
    filter: Entity<InputState>,
    role: Entity<InputState>,
    /// The project whose part is being typed.
    role_of: Option<String>,
    /// Picked ones first, in the ecosystem's order.
    rows: Vec<Candidate>,
    /// Members with no row here, kept as they are.
    missing: Vec<Member>,
    /// The row the arrow keys are on, by project.
    cursor: Option<String>,
    error: Option<String>,
    scroll: ScrollHandle,
    _subscriptions: Vec<Subscription>,
}

impl EcosystemDialog {
    #[allow(clippy::too_many_arguments)]
    fn new(
        owner: WeakEntity<Workspace>,
        store: Entity<EcosystemStore>,
        id: Option<String>,
        name: String,
        rows: Vec<Candidate>,
        missing: Vec<Member>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let name = cx.new(|cx| InputState::new(window, cx).default_value(name).placeholder("FieldHook"));
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder("Find a project"));
        let role = cx.new(|cx| InputState::new(window, cx).placeholder("web and backend, deploy first"));
        // Enter is a key binding, which runs before the view's key handler.
        let subscriptions = vec![
            cx.subscribe_in(&name, window, |v: &mut Self, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    v.filter.update(cx, |i, cx| i.focus(window, cx));
                }
            }),
            cx.subscribe_in(&filter, window, |v: &mut Self, _, event: &InputEvent, _, cx| match event {
                InputEvent::PressEnter { .. } => {
                    if let Some(id) = v.current(cx) {
                        v.toggle(&id, cx);
                    }
                }
                InputEvent::Change => {
                    v.cursor = None;
                    cx.notify();
                }
                _ => {}
            }),
            cx.subscribe_in(&role, window, |v: &mut Self, _, event: &InputEvent, window, cx| match event {
                InputEvent::PressEnter { .. } => {
                    v.keep_role(cx);
                    v.filter.update(cx, |i, cx| i.focus(window, cx));
                }
                InputEvent::Blur => v.keep_role(cx),
                _ => {}
            }),
        ];
        Self {
            owner,
            store,
            id,
            name,
            filter,
            role,
            role_of: None,
            rows,
            missing,
            cursor: None,
            error: None,
            scroll: ScrollHandle::new(),
            _subscriptions: subscriptions,
        }
    }

    fn shown(&self, cx: &App) -> Vec<&Candidate> {
        let filter = self.filter.read(cx).value().trim().to_lowercase();
        self.rows
            .iter()
            .filter(|c| {
                filter.is_empty() || c.name.to_lowercase().contains(&filter) || c.place.to_lowercase().contains(&filter)
            })
            .collect()
    }

    /// The row Enter and the Alt keys act on: the cursor's, else the first shown.
    fn current(&self, cx: &App) -> Option<String> {
        let shown = self.shown(cx);
        let on = shown.iter().find(|c| Some(&c.project) == self.cursor.as_ref()).or(shown.first())?;
        Some(on.project.clone())
    }

    fn step(&mut self, by: isize, cx: &mut Context<Self>) {
        let current = self.current(cx);
        let shown: Vec<String> = self.shown(cx).iter().map(|c| c.project.clone()).collect();
        let Some(at) = shown.iter().position(|p| Some(p) == current.as_ref()) else { return };
        // The first press only shows where the cursor is.
        let to = match self.cursor {
            Some(_) => (at as isize + by).clamp(0, shown.len() as isize - 1) as usize,
            None => at,
        };
        self.cursor = Some(shown[to].clone());
        self.scroll.scroll_to_item(to);
        cx.notify();
    }

    /// Pick a project, after those already picked, or leave it out.
    fn toggle(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(at) = self.rows.iter().position(|c| c.project == id) else { return };
        let mut row = self.rows.remove(at);
        row.picked = !row.picked;
        let end = self.rows.iter().filter(|c| c.picked).count();
        self.rows.insert(end, row);
        self.cursor = Some(id.to_string());
        self.error = None;
        cx.notify();
    }

    /// Move a picked project among the picked ones.
    fn reorder(&mut self, by: isize, cx: &mut Context<Self>) {
        let Some(id) = self.current(cx) else { return };
        let picked = self.rows.iter().filter(|c| c.picked).count();
        let Some(at) = self.rows.iter().position(|c| c.project == id && c.picked) else { return };
        if let Some(to) = at.checked_add_signed(by).filter(|to| *to < picked) {
            self.rows.swap(at, to);
            self.cursor = Some(id);
            cx.notify();
        }
    }

    fn edit_role(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.keep_role(cx);
        let Some(row) = self.rows.iter().find(|c| c.project == id && c.picked) else { return };
        let role = row.role.clone();
        self.role_of = Some(id.to_string());
        self.cursor = Some(id.to_string());
        self.role.update(cx, |i, cx| {
            i.set_value(role, window, cx);
            i.focus(window, cx);
        });
        cx.notify();
    }

    fn keep_role(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.role_of.take() else { return };
        let role = self.role.read(cx).value().trim().to_string();
        if let Some(row) = self.rows.iter_mut().find(|c| c.project == id) {
            row.role = role;
        }
        cx.notify();
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.keep_role(cx);
        let name = self.name.read(cx).value().trim().to_string();
        let mut members: Vec<Member> = self
            .rows
            .iter()
            .filter(|c| c.picked)
            .map(|c| Member { project: c.project.clone(), role: c.role.clone() })
            .collect();
        if name.is_empty() {
            self.error = Some("Give it a name.".into());
            self.name.update(cx, |i, cx| i.focus(window, cx));
            return cx.notify();
        }
        if members.is_empty() {
            self.error = Some("Pick at least one project.".into());
            return cx.notify();
        }
        members.extend(self.missing.iter().cloned());
        let id = self.id.clone();
        let (saved, error) = self.store.update(cx, |s, cx| {
            let saved = s.save(id.as_deref(), &name, members, cx);
            (saved, s.error.clone())
        });
        let Some(saved) = saved else {
            self.error = Some(error.unwrap_or_else(|| "It couldn't be saved.".into()));
            return cx.notify();
        };
        let new = self.id.is_none();
        let _ = self.owner.update(cx, |w, cx| {
            window.close_dialog(cx);
            w.sync_ecosystems(cx);
            if new {
                w.open_ecosystem(&saved, window, cx);
            }
        });
    }

    fn key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let k = &event.keystroke;
        if !k.modifiers.alt || k.modifiers.control || k.modifiers.platform {
            return;
        }
        match k.key.as_str() {
            "enter" => self.save(window, cx),
            "1" => self.name.update(cx, |i, cx| i.focus(window, cx)),
            "2" => self.filter.update(cx, |i, cx| i.focus(window, cx)),
            "p" => {
                if let Some(id) = self.current(cx) {
                    self.edit_role(&id, window, cx);
                }
            }
            "up" => self.reorder(-1, cx),
            "down" => self.reorder(1, cx),
            _ => return,
        }
        cx.stop_propagation();
    }

    fn render_row(&self, row: &Candidate, on: bool, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (muted, accent, warning) = (theme.muted_foreground, theme.primary, theme.warning);
        let (toggle, role) = (row.project.clone(), row.project.clone());
        let part: AnyElement = if self.role_of.as_ref() == Some(&row.project) {
            div().relative().w(px(260.)).child(Input::new(&self.role).small()).into_any_element()
        } else if row.picked {
            let label = if row.role.is_empty() { "Add its part".to_string() } else { row.role.clone() };
            div()
                .id(SharedString::from(format!("eco-role-{}", row.project)))
                .max_w(px(260.))
                .truncate()
                .text_xs()
                .cursor_pointer()
                .when(row.role.is_empty(), |el| el.text_color(muted))
                .child(label)
                .on_click(cx.listener(move |v, _, window, cx| v.edit_role(&role, window, cx)))
                .into_any_element()
        } else {
            div().into_any_element()
        };
        h_flex()
            .px_2()
            .py_1()
            .gap_2()
            .rounded_md()
            .when(on, |el| el.bg(accent.opacity(0.12)))
            .child(
                Checkbox::new(SharedString::from(format!("eco-pick-{}", row.project)))
                    .checked(row.picked)
                    .on_click(cx.listener(move |v, _: &bool, _, cx| v.toggle(&toggle, cx))),
            )
            .child(div().flex_none().max_w(px(220.)).truncate().child(row.name.clone()))
            .child(div().flex_1().min_w_0().truncate().text_xs().text_color(muted).child(row.place.clone()))
            .when_some(row.other.clone(), |el, other| {
                let text = if row.picked { format!("Leaves {other}") } else { format!("In {other}") };
                el.child(div().flex_none().text_xs().text_color(warning).child(text))
            })
            .child(part)
            .into_any_element()
    }
}

impl Render for EcosystemDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (muted, danger) = (cx.theme().muted_foreground, cx.theme().danger);
        let label = |s: &str| div().text_xs().text_color(muted).child(s.to_owned());
        let current = self.current(cx);
        let shown: Vec<Candidate> = self.shown(cx).into_iter().cloned().collect();
        let none = shown.is_empty();
        let rows: Vec<AnyElement> =
            shown.iter().map(|c| self.render_row(c, current.as_ref() == Some(&c.project), cx)).collect();
        v_flex()
            .id("ecosystem-form")
            .gap_2()
            .text_sm()
            .capture_key_down(cx.listener(Self::key))
            .capture_action(cx.listener(|v, _: &MoveDown, _, cx| {
                v.step(1, cx);
                cx.stop_propagation();
            }))
            .capture_action(cx.listener(|v, _: &MoveUp, _, cx| {
                v.step(-1, cx);
                cx.stop_propagation();
            }))
            .child(label("Name · Alt+1"))
            .child(Input::new(&self.name))
            .child(label("Projects · Alt+2 · ↑↓ and Enter pick · Alt+↑↓ order · Alt+P its part"))
            .child(Input::new(&self.filter))
            .child(
                v_flex()
                    .id("ecosystem-projects")
                    .h((window.viewport_size().height * 0.45).min(px(380.)))
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .children(rows)
                    .when(none, |el| el.child(label("No project matches"))),
            )
            .when_some(self.error.clone(), |el, error| el.child(div().text_xs().text_color(danger).child(error)))
            .child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().child(label("The order is what a suggested change set starts in.")))
                    .child(
                        Button::new("ecosystem-cancel")
                            .small()
                            .ghost()
                            .label("Cancel · Esc")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("ecosystem-save")
                            .small()
                            .primary()
                            .label("Save · Alt+Enter")
                            .on_click(cx.listener(|v, _, window, cx| v.save(window, cx))),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{Member, Workspace};
    use crate::ecosystem::{ChangeSet, Ecosystem, Step, tests::repo};
    use crate::store::{State, TabState};
    use crate::workspace::tests::open_quiet;
    use gpui_kit::{Entity, SharedString, TestAppContext, VisualTestContext, test::TestWindowExt as _};

    /// The demo project with two more beside it, `ios` in the ecosystem with it.
    fn open_group(cx: &mut TestAppContext) -> (VisualTestContext, Entity<Workspace>, crate::store::Paths, String) {
        let (window, workspace, paths, root) = open_quiet(cx);
        let mut cx = VisualTestContext::from_window(window, cx);
        let id = workspace.update_in(&mut cx, |w, _, cx| {
            for name in ["alone", "ios"] {
                let path = root.parent().unwrap().join(name);
                std::fs::create_dir_all(&path).unwrap();
                w.state.add_project(&path);
            }
            let members =
                ["demo-project", "ios"].map(|name| Member { project: project(w, name), role: String::new() }).to_vec();
            let id = w.ecosystems.update(cx, |s, cx| s.save(None, "Demo", members, cx)).unwrap();
            w.sync_ecosystems(cx);
            id
        });
        cx.run_until_parked();
        (cx, workspace, paths, id)
    }

    fn project(w: &Workspace, name: &str) -> String {
        w.state.projects.iter().find(|p| p.name == name).unwrap().id.clone()
    }

    #[gpui_kit::test]
    fn the_sidebar_keeps_an_ecosystem_together_and_its_header_opens_the_page(cx: &mut TestAppContext) {
        let (mut cx, workspace, paths, id) = open_group(cx);
        let cx = &mut cx;
        workspace.read_with(cx, |w, _| {
            let names: Vec<&str> = w.sidebar_groups().iter().map(|(p, _)| p.name.as_str()).collect();
            assert_eq!(names, ["demo-project", "ios", "alone"]);
        });
        cx.update(|window, cx| {
            window.render_frame(cx);
            window.click(SharedString::from(format!("ecosystem-{id}")), cx);
            window.render_frame(cx);
        });
        workspace.update(cx, |w, cx| {
            let active = w.active_project_id().unwrap();
            assert!(w.panes[&active].read(cx).ecosystem_on_screen().is_some());
            w.save_layouts(cx);
        });
        // The tab is saved, and an older one of a project that left is dropped.
        let saved = State::load(&paths).unwrap();
        let tabs = &saved.projects.iter().find(|p| p.name == "demo-project").unwrap().area.as_ref().unwrap().tabs;
        assert!(
            tabs.iter().any(|t| matches!(t, crate::store::SplitLayout::Pane { view: TabState::Ecosystem })),
            "{tabs:?}"
        );
    }

    #[gpui_kit::test]
    fn a_suggestion_becomes_a_change_set_worked_from_the_keyboard(cx: &mut TestAppContext) {
        let (mut cx, workspace, _, id) = open_group(cx);
        let cx = &mut cx;
        let view = workspace.update_in(cx, |w, window, cx| {
            w.open_ecosystem(&id, window, cx);
            w.ecosystem_views[&id].clone()
        });
        let (web, ios) = workspace.read_with(cx, |w, _| (project(w, "demo-project"), project(w, "ios")));
        view.update(cx, |v, cx| {
            let repos = vec![
                repo(&ios, "L/Hook-iOS", vec![(3, "feat/widget", "")]),
                repo(&web, "L/Hook", vec![(1, "feat/widget", "")]),
            ];
            v.pretend_repos(repos, cx)
        });
        cx.run_until_parked();
        let store = workspace.read_with(cx, |w, _| w.ecosystems.clone());
        let steps = |cx: &mut VisualTestContext| {
            store.read_with(cx, |s, _| {
                let change = &s.get(&id).unwrap().changes[0];
                let steps = change.steps.iter().map(|s| match s {
                    crate::ecosystem::Step::Pr { pr } => crate::ecosystem::short_reference(pr),
                    crate::ecosystem::Step::Task { text, done } => format!("{text}: {done}"),
                });
                steps.collect::<Vec<_>>()
            })
        };
        cx.update(|window, cx| window.render_frame(cx));
        cx.simulate_keystrokes("down enter");
        assert_eq!(steps(cx), ["Hook #1", "Hook-iOS #3"], "in the ecosystem's order");

        cx.update(|window, cx| window.render_frame(cx));
        cx.simulate_keystrokes("alt-a");
        cx.simulate_input("Deploy");
        cx.simulate_keystrokes("enter");
        cx.update(|window, cx| window.render_frame(cx));
        cx.simulate_input("ios #3");
        cx.simulate_keystrokes("enter");
        cx.update(|window, cx| window.render_frame(cx));
        cx.simulate_keystrokes("escape");
        assert_eq!(steps(cx), ["Hook #1", "Hook-iOS #3", "Deploy: false"], "the pull request is there already");

        cx.update(|window, cx| window.render_frame(cx));
        cx.simulate_keystrokes("down down down alt-up enter");
        assert_eq!(steps(cx), ["Hook #1", "Deploy: true", "Hook-iOS #3"]);
        cx.simulate_keystrokes("delete alt-f");
        assert_eq!(steps(cx), ["Hook #1", "Hook-iOS #3"]);
        store.read_with(cx, |s, _| assert!(s.get(&id).unwrap().changes[0].finished.is_some()));
    }

    #[gpui_kit::test]
    fn a_project_that_is_gone_is_read_once_and_leaves_when_removed(cx: &mut TestAppContext) {
        let (mut cx, workspace, _, id) = open_group(cx);
        let cx = &mut cx;
        let (view, store) = workspace.update_in(cx, |w, window, cx| {
            w.open_ecosystem(&id, window, cx);
            (w.ecosystem_views[&id].clone(), w.ecosystems.clone())
        });
        let elsewhere = Member { project: "other-machine".into(), role: String::new() };
        store.update(cx, |s, cx| s.edit(&id, |e| e.members.push(elsewhere), cx));
        view.update(cx, |v, cx| {
            assert!(v.would_read_again(cx), "a project was added");
            v.pretend_repos(Vec::new(), cx);
            assert!(!v.would_read_again(cx), "what couldn't be read isn't asked for in a loop");
        });
        let link = "https://github.com/L/Hook/pull/9";
        let change = ChangeSet::new("Work", vec![Step::parse(link).unwrap()]);
        store.update(cx, |s, cx| s.edit(&id, |e| e.changes.push(change), cx));
        view.read_with(cx, |v, cx| assert!(v.would_read_again(cx), "a pull request was added by its link"));

        let ios = workspace.read_with(cx, |w, _| project(w, "ios"));
        workspace.update_in(cx, |w, window, cx| w.remove_project(&ios, window, cx));
        store.read_with(cx, |s, _| assert!(!s.get(&id).unwrap().has(&ios)));
    }

    #[gpui_kit::test]
    fn the_dialog_makes_an_ecosystem_from_the_keyboard(cx: &mut TestAppContext) {
        let (mut cx, workspace, _, id) = open_group(cx);
        let cx = &mut cx;
        let alone = workspace.update_in(cx, |w, window, cx| {
            let alone = project(w, "alone");
            w.open_ecosystem_dialog(None, Some(alone.clone()), window, cx);
            alone
        });
        cx.update(|window, cx| window.render_frame(cx));
        cx.simulate_keystrokes("enter");
        cx.simulate_input("ios");
        cx.simulate_keystrokes("enter alt-p");
        cx.simulate_input("wrapper");
        cx.simulate_keystrokes("alt-enter");
        cx.run_until_parked();
        workspace.read_with(cx, |w, cx| {
            let store = w.ecosystems.read(cx);
            let (new, eco): (&str, &Ecosystem) = store.of(&alone).unwrap();
            assert_ne!(new, id);
            assert_eq!(eco.name, "alone", "named after its first project until renamed");
            let ios = project(w, "ios");
            assert_eq!(eco.members[1], Member { project: ios.clone(), role: "wrapper".into() });
            assert!(!store.get(&id).unwrap().has(&ios), "it left the first");
        });
    }
}
