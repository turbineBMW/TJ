//! The Add project dialog: type a folder's path, with its subfolders listed as you go, instead
//! of hunting through the system file picker. The picker is still a button away.
//!
//! The path box keeps the keyboard. Up/Down pick a listed folder and fill it in, `/` steps
//! into the picked folder, Enter takes the pick and Enter again adds the project. A name that
//! doesn't exist yet, in a folder that does, is created. Escape closes.

use std::collections::HashSet;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::base::{h_flex, v_flex};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    input::{Input, InputEvent, InputState, MoveDown, MoveUp},
};
use gpui_kit::{TestSupportExt as _, prelude::FluentBuilder as _, *};

use crate::store::{expand_tilde, home_dir};
use crate::workspace::Workspace;

const ROW_HEIGHT: f32 = 30.;
/// The list keeps this height whether it has rows or not, so the dialog doesn't jump.
const LIST_HEIGHT: f32 = 8. * ROW_HEIGHT;

/// What the path typed so far names, and what to tell the user about it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PathCheck {
    resolved: PathBuf,
    /// An existing folder: Enter adds it.
    existing: bool,
    /// Doesn't exist yet, but its parent folder does: Enter creates it and adds it.
    new_folder: bool,
    helper: String,
    error: Option<String>,
}

/// The folders listed under the path box: the subfolders of the folder typed so far whose names
/// start with the last part typed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Suggestions {
    /// The text before the last part: what a picked name is appended to.
    prefix: String,
    names: Vec<String>,
    picked: Option<usize>,
}

impl Suggestions {
    /// The path box's text with the folder at `ix` filled in.
    fn text_for(&self, ix: usize) -> Option<String> {
        self.names.get(ix).map(|name| format!("{}{name}", self.prefix))
    }
}

pub struct AddProjectView {
    workspace: WeakEntity<Workspace>,
    input: Entity<InputState>,
    /// Where a relative path starts.
    base: PathBuf,
    suggestions: Suggestions,
    /// Enter closed the list; typing opens it again.
    dismissed: bool,
    /// Creating the new folder failed.
    failure: Option<String>,
    /// Folders already in TJ, marked in the list.
    known: HashSet<PathBuf>,
    scroll: UniformListScrollHandle,
    _subscriptions: Vec<Subscription>,
}

impl AddProjectView {
    pub fn new(
        workspace: WeakEntity<Workspace>,
        base: PathBuf,
        known: HashSet<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let start = display_dir(&base);
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("~/Projects/app"));
        // Unlike `default_value`, this leaves the caret at the end, ready to type a name.
        input.update(cx, |i, cx| i.set_value(start.clone(), window, cx));
        let subscriptions =
            vec![cx.subscribe_in(&input, window, |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    this.relist(cx);
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    if !this.dismiss_for_enter(cx) {
                        this.accept(window, cx);
                    }
                    cx.notify();
                }
                _ => {}
            })];
        let suggestions = suggest(&start, &base);
        Self {
            workspace,
            input,
            base,
            suggestions,
            dismissed: false,
            failure: None,
            known,
            scroll: UniformListScrollHandle::new(),
            _subscriptions: subscriptions,
        }
    }

    pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |i, cx| i.focus(window, cx));
    }

    fn text(&self, cx: &App) -> String {
        self.input.read(cx).value().to_string()
    }

    fn list_shown(&self) -> bool {
        !self.dismissed && !self.suggestions.names.is_empty()
    }

    /// List the folders matching what's typed now, nothing picked.
    fn relist(&mut self, cx: &App) {
        self.suggestions = suggest(&self.text(cx), &self.base);
        self.dismissed = false;
        self.failure = None;
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
    }

    /// Replace the path box's text without listing again (the list stays, with its pick).
    fn set_text(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |i, cx| {
            i.set_value(text.to_string(), window, cx);
            i.focus(window, cx);
        });
        self.failure = None;
    }

    fn move_pick(&mut self, step: isize, window: &mut Window, cx: &mut Context<Self>) {
        if !self.list_shown() {
            return;
        }
        let count = self.suggestions.names.len() as isize;
        let next = match self.suggestions.picked {
            Some(ix) => (ix as isize + step).rem_euclid(count),
            None if step < 0 => count - 1,
            None => 0,
        };
        self.pick(next as usize, window, cx);
    }

    /// Pick the folder at `ix` and fill it into the path box.
    fn pick(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(text) = self.suggestions.text_for(ix) else { return };
        self.suggestions.picked = Some(ix);
        self.set_text(&text, window, cx);
        self.scroll.scroll_to_item(ix, ScrollStrategy::Nearest);
        cx.notify();
    }

    /// `/` with a folder picked: step into it and list its subfolders. False leaves the `/` to
    /// be typed.
    fn descend(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(text) = self.suggestions.picked.and_then(|ix| self.suggestions.text_for(ix)) else {
            return false;
        };
        let text = if text.ends_with('/') { text } else { format!("{text}/") };
        self.set_text(&text, window, cx);
        self.relist(cx);
        cx.notify();
        true
    }

    /// The first Enter only closes the list while a folder is picked, or while folders are
    /// listed for a name that doesn't exist, so a half-typed name isn't created by accident.
    fn dismiss_for_enter(&mut self, cx: &App) -> bool {
        let dismiss =
            self.list_shown() && (self.suggestions.picked.is_some() || !resolve(&self.text(cx), &self.base).exists());
        if dismiss {
            self.dismissed = true;
        }
        dismiss
    }

    /// Add the folder typed, creating it first if it's new.
    fn accept(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match target(&self.text(cx), &self.base) {
            Some(Ok(path)) => {
                window.close_dialog(cx);
                let _ = self.workspace.update(cx, |w, cx| w.add_project(&path, window, cx));
            }
            Some(Err(err)) => {
                self.failure = Some(format!("Couldn't create the folder: {err}"));
                cx.notify();
            }
            None => {}
        }
    }

    /// Close this and open the system file picker instead.
    fn browse(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.close_dialog(cx);
        let _ = self.workspace.update(cx, |w, cx| w.browse_for_project(window, cx));
    }
}

impl Render for AddProjectView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let text = self.text(cx);
        let shown = self.list_shown();
        let check = check_path(&text, &self.base, shown, shown && self.suggestions.picked.is_some());
        let error = self.failure.clone().or(check.error.clone());
        let can_add = check.existing || check.new_folder;
        let theme = cx.theme();
        let (fg, muted, hover, picked, danger, border) = (
            theme.foreground,
            theme.foreground.opacity(0.6),
            theme.accent.opacity(0.5),
            theme.accent,
            theme.danger,
            theme.border,
        );

        let list = if shown {
            let names = Rc::new(self.suggestions.names.clone());
            let marks: Rc<Vec<bool>> = Rc::new(
                names
                    .iter()
                    .map(|name| {
                        let path = resolve(&format!("{}{name}", self.suggestions.prefix), &self.base);
                        self.known.contains(&path)
                    })
                    .collect(),
            );
            let current = self.suggestions.picked;
            let view = cx.entity().downgrade();
            uniform_list("add-project-list", names.len(), move |range, _, _| {
                range
                    .map(|ix| {
                        let view = view.clone();
                        h_flex()
                            .id(SharedString::from(format!("add-project-{}", names[ix])))
                            .test_support()
                            .w_full()
                            .h(px(ROW_HEIGHT))
                            .px_2()
                            .gap_2()
                            .rounded_md()
                            .cursor_pointer()
                            .when(current == Some(ix), |el| el.bg(picked))
                            .hover(|el| el.bg(hover))
                            .on_click(move |_, window, cx| {
                                let _ = view.update(cx, |v, cx| v.pick(ix, window, cx));
                            })
                            .child(Icon::new(IconName::Folder).small().text_color(muted))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .text_sm()
                                    .text_color(fg)
                                    .child(names[ix].clone()),
                            )
                            .when(marks[ix], |el| {
                                el.child(div().flex_none().text_xs().text_color(muted).child("In TJ"))
                            })
                    })
                    .collect()
            })
            .track_scroll(&self.scroll)
            .size_full()
            .into_any_element()
        } else {
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_sm()
                .text_color(muted)
                .child(if self.dismissed { "Press Enter to add it." } else { "No folders here." })
                .into_any_element()
        };

        v_flex()
            .gap_3()
            // The path box keeps the keyboard; Up and Down move through the list instead.
            .capture_action(cx.listener(|this, _: &MoveUp, window, cx| {
                this.move_pick(-1, window, cx);
                cx.stop_propagation();
            }))
            .capture_action(cx.listener(|this, _: &MoveDown, window, cx| {
                this.move_pick(1, window, cx);
                cx.stop_propagation();
            }))
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                let k = &event.keystroke;
                if k.key == "/" && !k.modifiers.modified() && this.descend(window, cx) {
                    cx.stop_propagation();
                }
            }))
            .child(
                div().text_sm().text_color(muted).child("Type a folder's path, or a new folder's name to create it."),
            )
            .child(Input::new(&self.input))
            .child(div().h(px(LIST_HEIGHT)).p_1().rounded_md().border_1().border_color(border).child(list))
            .child(div().text_xs().text_color(muted).child(check.helper))
            .children(error.map(|e| div().text_xs().text_color(danger).child(e)))
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("add-project-browse")
                            .small()
                            .ghost()
                            .icon(IconName::FolderOpen)
                            .label("Browse…")
                            .tooltip("Pick the folder in the system file picker")
                            .on_click(cx.listener(|this, _, window, cx| this.browse(window, cx))),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("add-project-cancel")
                            .small()
                            .outline()
                            .label("Cancel")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("add-project-add")
                            .small()
                            .primary()
                            .label(if check.new_folder { "Create and add" } else { "Add project" })
                            .disabled(!can_add)
                            .on_click(cx.listener(|this, _, window, cx| this.accept(window, cx))),
                    ),
            )
    }
}

/// How a folder starts out in the path box: `~/` for home, with a trailing `/` so its
/// subfolders are listed.
fn display_dir(path: &Path) -> String {
    let home = home_dir();
    let shown = match path.strip_prefix(&home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    };
    if shown.ends_with('/') { shown } else { format!("{shown}/") }
}

/// The folder the text names: `~` expanded, and a relative path taken from `base`.
fn resolve(input: &str, base: &Path) -> PathBuf {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return base.to_path_buf();
    }
    let expanded = expand_tilde(trimmed, &home_dir());
    if expanded.is_absolute() { expanded } else { base.join(expanded) }
}

/// The folder to add, made first when the text names a new one. None while it names neither.
fn target(input: &str, base: &Path) -> Option<std::io::Result<PathBuf>> {
    let check = check_path(input, base, false, false);
    if check.existing {
        Some(Ok(check.resolved))
    } else if check.new_folder {
        Some(fs::create_dir(&check.resolved).map(|()| check.resolved))
    } else {
        None
    }
}

fn check_path(input: &str, base: &Path, listed: bool, picked: bool) -> PathCheck {
    let resolved = resolve(input, base);
    let existing = resolved.is_dir();
    let parent = resolved.parent().filter(|p| p.is_dir());
    let new_folder = !resolved.exists()
        && parent.is_some()
        && matches!(resolved.components().next_back(), Some(Component::Normal(_)));
    let shown = resolved.display();
    let helper = if listed && picked {
        "Enter takes the folder picked; Enter again adds it. / opens it.".to_string()
    } else if existing && !input.trim().ends_with('/') {
        format!("Enter adds {shown}. Type / to list its folders.")
    } else if listed && new_folder {
        "↑↓ pick a folder, or press Enter twice to create this one.".to_string()
    } else if listed {
        "↑↓ pick a folder · / opens it · Esc closes".to_string()
    } else if existing {
        format!("Enter adds {shown}.")
    } else if new_folder {
        format!("Enter creates {shown} and adds it.")
    } else {
        "Type a folder's path.".to_string()
    };
    let error = if existing || new_folder {
        None
    } else if resolved.exists() {
        Some("That's a file, not a folder.".to_string())
    } else if parent.is_none() {
        Some("The folder it would go in doesn't exist.".to_string())
    } else {
        Some("No such folder.".to_string())
    };
    PathCheck { resolved, existing, new_folder, helper, error }
}

fn suggest(input: &str, base: &Path) -> Suggestions {
    let Some((dir, prefix, part)) = split_input(input, base) else { return Suggestions::default() };
    Suggestions { names: matching_folders(&dir, &part), prefix, picked: None }
}

/// The folder to list, the text before the last part, and the last part.
fn split_input(input: &str, base: &Path) -> Option<(PathBuf, String, String)> {
    let trimmed = input.trim();
    if trimmed == "~" {
        return None;
    }
    if trimmed.ends_with('/') {
        return Some((resolve(trimmed, base), trimmed.to_string(), String::new()));
    }
    let cut = trimmed.rfind('/').map_or(0, |ix| ix + 1);
    let (prefix, part) = trimmed.split_at(cut);
    let dir = if prefix.is_empty() { base.to_path_buf() } else { resolve(prefix, base) };
    Some((dir, prefix.to_string(), part.to_string()))
}

/// The subfolders of `dir` whose names start with `part` (case-insensitively), sorted. Hidden
/// ones only once `part` starts with a dot.
fn matching_folders(dir: &Path, part: &str) -> Vec<String> {
    let hidden = part.starts_with('.');
    let part = part.to_lowercase();
    let mut names: Vec<String> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        // Follows symlinks, so a link to a folder is listed too.
        .filter(|entry| entry.path().is_dir())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| (hidden || !name.starts_with('.')) && name.to_lowercase().starts_with(&part))
        .collect();
    names.sort_by_key(|name| name.to_lowercase());
    names
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use super::{check_path, display_dir, matching_folders, resolve, split_input, suggest, target};
    use crate::store::home_dir;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tj-test-add-{name}-{}", crate::store::new_id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn paths_expand_home_and_start_relative_ones_at_the_base() {
        let base = Path::new("/tmp/work");
        assert_eq!(resolve("project", base), Path::new("/tmp/work/project"));
        assert_eq!(resolve("~/Code", base), home_dir().join("Code"));
        assert_eq!(resolve("  ", base), base);
    }

    #[test]
    fn the_last_part_filters_the_folders_listed() {
        let dir = temp_dir("filter");
        for name in ["FieldHook-a", "fieldhook-b", "Other", ".hidden"] {
            fs::create_dir(dir.join(name)).unwrap();
        }
        fs::write(dir.join("Fnotes.txt"), "").unwrap();
        let found = suggest(&format!("{}/f", dir.display()), &dir);
        assert_eq!(found.prefix, format!("{}/", dir.display()));
        assert_eq!(found.names, ["FieldHook-a", "fieldhook-b"], "folders only, any case");
        assert_eq!(found.text_for(1), Some(format!("{}/fieldhook-b", dir.display())));

        let all = suggest(&format!("{}/", dir.display()), &dir);
        assert_eq!(all.names, ["FieldHook-a", "fieldhook-b", "Other"], "a trailing / lists everything but hidden");
        assert_eq!(matching_folders(&dir, ".h"), [".hidden"]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn splitting_handles_root_relative_and_home() {
        let base = Path::new("/tmp/work");
        assert_eq!(split_input("/usr/lo", base), Some((PathBuf::from("/usr"), "/usr/".into(), "lo".into())));
        assert_eq!(
            split_input("projects/li", base),
            Some((PathBuf::from("/tmp/work/projects"), "projects/".into(), "li".into()))
        );
        assert_eq!(split_input("~", base), None);
    }

    #[test]
    fn an_existing_folder_can_be_added() {
        let dir = temp_dir("existing");
        let check = check_path(&format!("{}/", dir.display()), &dir, false, false);
        assert!(check.existing && check.error.is_none());
        assert_eq!(target(&dir.display().to_string(), &dir).unwrap().unwrap(), dir);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_new_name_in_an_existing_folder_is_created() {
        let dir = temp_dir("new");
        let check = check_path(&format!("{}/fresh", dir.display()), &dir, false, false);
        assert!(!check.existing && check.new_folder && check.error.is_none());
        let made = target("fresh/", &dir).expect("addable").expect("created");
        assert_eq!(made, dir.join("fresh"));
        assert!(made.is_dir());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_new_name_under_a_missing_folder_is_refused() {
        let dir = temp_dir("missing");
        let check = check_path(&format!("{}/missing/fresh", dir.display()), &dir, false, false);
        assert!(!check.new_folder);
        assert_eq!(check.error.as_deref(), Some("The folder it would go in doesn't exist."));
        assert!(target("missing/fresh", &dir).is_none());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn folders_start_out_with_home_shortened_and_a_trailing_slash() {
        let home = home_dir();
        assert_eq!(display_dir(&home), "~/");
        assert_eq!(display_dir(&home.join("Projects")), "~/Projects/");
        assert_eq!(display_dir(Path::new("/srv/code")), "/srv/code/");
        assert_eq!(display_dir(Path::new("/")), "/");
    }
}
