//! TJ: a native GUI for coding agents.

mod accounts;
mod activity;
mod add_project;
mod agent;
mod agent_icon;
mod agent_slot;
mod askpass;
mod attention;
mod box_drawing;
mod caret;
mod changes;
mod clawd;
mod composer;
mod council;
mod delivery;
mod demo;
mod ecosystem;
mod ecosystem_view;
mod fix_prompt;
mod fonts;
mod github;
mod github_view;
mod grow;
mod handoff;
mod harness;
mod helper;
mod highlight;
mod history;
mod images;
mod keybindings;
mod keymap;
mod labels;
mod line_comment;
mod md_link;
mod mobile_github;
mod mobile_sync;
mod notes;
mod notes_mcp;
mod notes_view;
mod omarchy;
mod overview;
mod panes;
mod power_profile;
mod pr_draft;
mod project_image;
mod prs_view;
mod relay;
mod remote;
mod rewind;
mod sample;
mod search;
mod search_view;
mod settings;
mod settings_view;
mod side_question;
mod spawn_trace;
mod store;
mod summary;
mod switcher;
mod terminal;
mod thread;
mod tool_card;
mod tracked;
mod update;
mod usage;
mod usage_history;
mod usage_view;
mod watch;
mod working;
mod workspace;
mod worktree;

use std::path::PathBuf;

use gpui_kit::*;

use workspace::{Launch, Workspace};

/// Command-line options. The test hooks let a window be exercised without clicks.
#[derive(Default)]
struct Args {
    /// `stream` or `firehose`: play the canned sample reply; `status`: walk through the
    /// working statuses.
    demo: Option<String>,
    /// Play back a recorded session file through the real parser.
    replay: Option<PathBuf>,
    /// Send this prompt to the agent at launch.
    prompt: Option<String>,
    /// Model alias or id for Claude, e.g. `haiku`.
    model: Option<String>,
    /// Text to type into the terminal at launch (`\r` for Enter).
    type_text: Option<String>,
    /// Open this project folder (added if new).
    project: Option<PathBuf>,
    /// Open the project's Changes tab on its Review step.
    review: bool,
    /// Open the project's GitHub tab.
    github: bool,
    /// Open the project's notes.
    notes: bool,
    /// Open the usage history.
    usage: bool,
    /// Open the project's ecosystem.
    ecosystem: bool,
}

impl Args {
    fn parse() -> Self {
        let args: Vec<String> = std::env::args().collect();
        let value = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
        Self {
            demo: value("--demo"),
            replay: value("--replay").map(PathBuf::from),
            prompt: value("--prompt"),
            model: value("--model"),
            type_text: value("--type"),
            project: value("--project").map(PathBuf::from),
            review: args.iter().any(|a| a == "--review"),
            github: args.iter().any(|a| a == "--github"),
            notes: args.iter().any(|a| a == "--notes"),
            usage: args.iter().any(|a| a == "--usage"),
            ecosystem: args.iter().any(|a| a == "--ecosystem"),
        }
    }

    fn launch(self) -> Launch {
        let scripted = if let Some(path) = &self.replay {
            Some(demo::replay(path).unwrap_or_default())
        } else {
            self.demo.as_deref().map(|kind| match kind {
                "status" => demo::status_tour(),
                kind => demo::sample_stream(kind != "stream"),
            })
        };
        // Demos and replays run in a throwaway folder so they never touch saved projects.
        let paths = scripted
            .as_ref()
            .map(|_| store::Paths::in_dir(&std::env::temp_dir().join(format!("tj-demo-{}", std::process::id()))));
        let prompt = self.prompt.or_else(|| scripted.as_ref().map(|_| sample::USER_PROMPT.to_string()));
        Launch {
            host: false,
            project: self.project,
            prompt,
            model: self.model,
            scripted,
            type_text: self.type_text,
            paths,
            home: None,
            shell: None,
            no_summaries: false,
            review: self.review,
            github: self.github,
            notes: self.notes,
            usage: self.usage,
            ecosystem: self.ecosystem,
        }
    }
}

fn main() {
    // `tj notes-mcp …`: the notes server TJ gives each Claude session, not the app.
    let raw: Vec<String> = std::env::args().skip(1).collect();
    if raw.first().map(String::as_str) == Some("notes-mcp") {
        let result = notes_mcp::Context::from_args(&raw).and_then(|context| notes_mcp::run(&context));
        if let Err(err) = result {
            eprintln!("tj notes-mcp: {err:#}");
            std::process::exit(1);
        }
        return;
    }
    let host = match raw.first().map(String::as_str) {
        Some("pair") => {
            if let Err(e) = remote::pair_cli() {
                eprintln!("{e:#}");
                std::process::exit(1)
            }
            return;
        }
        Some("relay") => {
            if let Err(e) = relay::cli(&raw[1..]) {
                eprintln!("{e:#}");
                std::process::exit(1)
            }
            return;
        }
        Some("revoke") => {
            return remote::revoke(raw.get(1).expect("tj revoke DEVICE_ID")).expect("revoke phone key");
        }
        Some("host") => Some(remote::Host::bind().expect("start TJ host")),
        Some("detach") => {
            if !remote::desktop(true) {
                eprintln!("No running TJ host")
            }
            return;
        }
        None if remote::desktop(false) || remote::autostart() => return,
        _ => None,
    };
    let args = Args::parse();
    // The icon SVGs (the full Lucide set) must be registered, or icons render blank.
    let app = gpui_kit::application();
    let app = if host.is_some() {
        app.with_quit_mode(QuitMode::Explicit).with_windowing(WindowingRequest::Headless)
    } else {
        app
    };
    app.with_assets(gpui_kit::assets::AllAssets).run(move |cx| {
        gpui_kit::init(cx);
        // Notifications go out as TJ, which also finds TJ's launcher entry and its icon.
        cx.set_app_identity("dev.turbinebmw.TJ", "TJ");
        caret::init(cx);
        // gpui keeps running after its last window closes; TJ has only one, so quit with it.
        // Dropping the workspace also stops its claude processes.
        if host.is_none() {
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();
        }
        let mut launch = args.launch();
        launch.host = host.is_some();
        let paths = launch.paths.clone().unwrap_or_else(store::Paths::from_env);
        let settings = settings::Settings::load(&paths);
        let follow = settings.follow_omarchy_theme;
        let transparent = settings.transparent_sidebar;
        fonts::init(cx);
        cx.set_global(settings);
        omarchy::apply(cx, follow);
        omarchy::watch(cx);
        // Draw the sidebar opaque while the system is in power-saver.
        power_profile::watch(cx);
        // After the settings: the app shortcuts take their keys from them.
        keymap::init(cx);

        let (window, workspace) =
            open_workspace(transparent, cx, |window, cx| cx.new(|cx| Workspace::new(launch, window, cx)));
        if let Some(host) = host { host.start(window, workspace, transparent, cx) } else { cx.activate(true) }
    });
}

fn open_workspace(
    transparent: bool,
    cx: &mut App,
    build: impl FnOnce(&mut Window, &mut App) -> Entity<Workspace>,
) -> (AnyWindowHandle, Entity<Workspace>) {
    // GNOME-style: no title bar; the sidebar and content headers move the window.
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(None, size(px(1500.), px(940.)), cx))),
        // Matches the installed .desktop file, so the launcher and the window list show
        // TJ's icon for the running window.
        app_id: Some("dev.turbinebmw.TJ".into()),
        titlebar: None,
        window_decorations: Some(WindowDecorations::Client),
        // Stay opaque unless sidebar transparency is on, so the compositor can skip alpha
        // blending and blur behind the window.
        window_background: if transparent {
            WindowBackgroundAppearance::Transparent
        } else {
            WindowBackgroundAppearance::Opaque
        },
        ..Default::default()
    };
    let (window, workspace) = gpui_kit::open_window(options, cx, build).expect("failed to open window");
    // gpui-kit's root paints the theme background over the whole window. The root's own
    // style is applied after that, so clear it there: TJ's content area paints its own
    // background, and the sidebar can then be see-through.
    if let Some(root) = window.downcast::<gpui_kit::base::Root>() {
        let _ = root.update(cx, |root, _, _| {
            root.style().background = Some(gpui_kit::transparent_black().into());
        });
    }
    (window, workspace)
}
