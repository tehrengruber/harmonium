// Without every extension registered, part of the API they use goes unused.
#![cfg_attr(
    not(all(
        feature = "collab",
        feature = "agent-state",
        feature = "review",
        feature = "file-view"
    )),
    allow(dead_code)
)]

mod about;
#[cfg(feature = "agent-state")]
mod agent_state;
mod agents;
mod assets;
#[cfg(feature = "collab")]
mod collab;
mod dialogs;
mod extension;
mod fatal;
#[cfg(feature = "file-view")]
mod file_view;
#[cfg(feature = "file-view")]
mod fold;
mod fsutil;
mod git;
mod language;
mod launch;
mod log;
#[cfg(feature = "math")]
mod math;
#[cfg(feature = "mcp")]
mod mcp;
mod paging;
mod planner;
mod platform;
mod reorder;
#[cfg(feature = "review")]
mod review;
mod shell;
mod shell_syntax;
mod state;
mod terminal;
mod text;
mod theme;
mod thread;
mod ui;
mod workspace;

use gpui::{
    actions, px, size, App, AppContext as _, Bounds, KeyBinding, TitlebarOptions, WindowBounds,
    WindowOptions,
};

/// The windows' identity: the Wayland app_id, and on X11 both halves of
/// WM_CLASS (gpui writes it as instance and class). It is the name of
/// packaging/harmonium.desktop, which is how GNOME and KDE match the window
/// to its entry and icon, and what a notifier told to keep quiet while
/// harmonium has focus (claude-isol's `--quiet-when`) matches. Changing it
/// breaks both.
pub const APP_ID: &str = "harmonium";

actions!(
    harmonium,
    [Quit, NewTerminalTab, NewTask, SearchTerminal, FocusFilter]
);

/// The saved session, claimed for this process — or a message and a non-zero
/// exit. Both failures end the same way, because both would end in one session
/// being written over another: a state file that can't be read would look like
/// a fresh install and be saved over, and a second harmonium would race the
/// first one's saves.
fn load_state_or_exit() -> (state::StateFile, state::AppState) {
    let error = match state::StateFile::load() {
        Ok(loaded) => return loaded,
        Err(error) => error,
    };
    let advice = match error {
        state::LoadError::Locked { .. } => "Not starting: the two would each save their own \
             session over the other's. Close the running one first."
            .to_string(),
        state::LoadError::Unreadable(_) => format!(
            "Not starting: continuing would overwrite this file with a fresh state and lose the \
             projects and presets in it. Move {} aside (or repair it) and start harmonium again.",
            state::state_file().display()
        ),
    };
    // The terminal first, and unconditionally: it costs nothing, it is what a
    // launch from a shell wants, and it is still there if the window below
    // can't be opened.
    eprintln!("harmonium: {error}");
    eprintln!("{advice}");
    // Launched from a desktop file or a launcher there is no terminal to read
    // that in, and an app that exits silently looks broken rather than refused.
    fatal::show(
        "Harmonium can't start",
        vec![error.to_string().into(), advice.into()],
    );
    std::process::exit(1);
}

fn main() {
    // Before anything reads the environment, and before any thread exists.
    platform::inherit_login_environment();
    env_logger::init();
    // Before any state is read: the agents compiled in, and the environments
    // they add to.
    #[allow(unused_mut)]
    let mut environments: Vec<&'static str> = Vec::new();
    #[cfg(feature = "mcp")]
    environments.push(mcp::ENVIRONMENT);
    #[cfg(feature = "agent-state")]
    environments.push(agent_state::ENVIRONMENT);
    #[allow(unused_mut)]
    let mut compiled: Vec<state::Agent> = Vec::new();
    #[cfg(feature = "claude")]
    compiled.push(agents::claude::AGENT);
    #[cfg(feature = "opencode")]
    compiled.push(agents::opencode::AGENT);
    #[cfg(feature = "pi")]
    compiled.push(agents::pi::AGENT);
    state::set_agents(environments, compiled);
    // Debug helper: `harmonium plan <repo> <task…>` prints the derived plan and
    // exits, without starting the UI.
    let args: Vec<String> = std::env::args().collect();
    if args.len() >= 4 && args[1] == "plan" {
        let repo = std::path::PathBuf::from(&args[2]);
        let task = args[3..].join(" ");
        // Reads without claiming the session: this helper never saves, and
        // should work while harmonium itself is running.
        let settings = match state::read_state() {
            Ok(state) => state.settings,
            Err(error) => {
                eprintln!("harmonium: {error:#}");
                std::process::exit(1);
            }
        };
        // Same resolution as the UI: an explicit command, else the selected
        // agent preset, else the default. Preset environments are a UI concern
        // and stay out of this debug helper.
        let preset = settings
            .planner_preset
            .as_ref()
            .and_then(|id| settings.presets.iter().find(|p| p.id == *id))
            .map(|preset| preset.resolved(&settings.presets));
        let vars = launch::planner_task_env(&state::project_name_from_path(&repo), &repo);
        let planner_settings = planner::PlannerSettings {
            command: settings.planner_command,
            preset_argv: preset
                .as_ref()
                .map(|p| launch::planner_argv("", p, &settings.planner_model))
                .unwrap_or_default(),
            env: vars.clone(),
            model: settings.planner_model,
        };
        match planner::plan_task(&repo, &task, None, &planner_settings) {
            Ok(plan) => println!("{plan:#?}"),
            Err(error) => {
                eprintln!("planner failed ({error}), fallback:");
                println!("{:#?}", planner::fallback_plan(&repo, &task));
            }
        }
        return;
    }

    // Before anything is opened: a state file we can't read is fatal, and the
    // message for it belongs on the terminal, not behind a window.
    let (state_file, state) = load_state_or_exit();
    git::lock_agent_worktrees(&state);
    if let Some(problem) = shell::bash_problem() {
        eprintln!("harmonium: {problem}");
        fatal::show("Harmonium can't start", vec![problem.into()]);
        std::process::exit(1);
    }

    // gpui never quits on its own when the last window closes, so that is
    // ours to do. It must not happen inside gpui's window teardown: on X11
    // that runs while the platform client's RefCell is borrowed for the
    // event being handled, and `App::quit` re-enters it ("RefCell already
    // borrowed"). Hence the deferred quit one tick later, below.
    let app = gpui_platform::application().with_assets(assets::Assets);

    app.run(|cx: &mut App| {
        // Component library: must be initialised before any of its widgets
        // are built, and it owns the window's root element (see `Root`).
        gpui_component::init(cx);
        // Undoes the tab/shift-tab bindings the line above installs, but only
        // over a terminal — where the key belongs to the shell.
        terminal::view::init(cx);
        workspace::init_filter_keys(cx);
        dialogs::init(cx);
        ui::init_keys(cx);
        paging::init(cx);
        theme::sync_component_theme(cx);

        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.spawn(async move |cx| {
                    cx.update(|cx| cx.quit());
                })
                .detach();
            }
        })
        .detach();

        cx.bind_keys([KeyBinding::new(platform::keys::QUIT, Quit, None)]);
        cx.on_action(|_: &Quit, cx| cx.quit());

        // New shell tab for the selected agent, handled by the workspace.
        // Key bindings are matched before any `on_key_down` listener, so this
        // wins over the focused terminal's keyboard passthrough; excluding
        // the Input context keeps it inert while a dialog field has the keyboard.
        cx.bind_keys([KeyBinding::new(
            platform::keys::NEW_TERMINAL_TAB,
            NewTerminalTab,
            Some("!Input"),
        )]);

        // A new task in the project on screen. Bound in text fields too: the
        // task form itself is one, and so is the sidebar's filter.
        cx.bind_keys([KeyBinding::new(platform::keys::NEW_TASK, NewTask, None)]);

        // Search the visible terminal's scrollback. Bound everywhere *except*
        // a focused text field, so it can't fire while the search box itself
        // has the keyboard.
        cx.bind_keys([KeyBinding::new(
            platform::keys::SEARCH_TERMINAL,
            SearchTerminal,
            Some("!Input"),
        )]);

        let bounds = Bounds::centered(None, size(px(1280.), px(820.)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                app_id: Some(APP_ID.into()),
                titlebar: Some(TitlebarOptions {
                    title: Some("Harmonium".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            |window, cx| {
                let workspace =
                    cx.new(|cx| workspace::Workspace::new(state, state_file, window, cx));
                // Everything an extension does goes through this handle.
                #[cfg_attr(
                    not(any(feature = "mcp", feature = "agent-state", feature = "claude")),
                    allow(unused_variables)
                )]
                let host = extension::Host::new(workspace.downgrade());
                #[cfg(feature = "mcp")]
                #[cfg_attr(
                    not(any(feature = "collab", feature = "review", feature = "file-view")),
                    allow(unused_variables)
                )]
                let mcp = mcp::install(&host, window, cx);
                #[cfg(feature = "collab")]
                if let Some(mcp) = &mcp {
                    collab::install(&host, mcp, cx);
                }
                #[cfg(feature = "review")]
                if let Some(mcp) = &mcp {
                    review::install(&host, mcp, cx);
                }
                #[cfg(feature = "file-view")]
                if let Some(mcp) = &mcp {
                    file_view::install(&host, mcp, cx);
                }
                #[cfg(feature = "agent-state")]
                agent_state::install(&host, window, cx);
                #[cfg(feature = "claude")]
                agents::claude::install(&host, cx);
                // A window-manager close (e.g. i3 `kill` sending
                // WM_DELETE_WINDOW) only reaches us through this hook; gpui
                // removes the window — and drops the workspace — before any
                // app-quit observer runs, so the session is saved here.
                window.on_window_should_close(cx, {
                    let workspace = workspace.clone();
                    move |_, cx| {
                        workspace.update(cx, |workspace, cx| workspace.save_session(cx));
                        true
                    }
                });
                // gpui-component keeps dialog state on `Root`, so it has to be
                // the window's root element; it draws the dialogs over the view
                // it is given, `WindowRoot`, which keeps the workspace cached
                // under them.
                let root = cx.new(|_| workspace::WindowRoot::new(workspace));
                cx.new(|cx| gpui_component::Root::new(gpui::AnyView::from(root), window, cx))
            },
        )
        .expect("failed to open window");
        cx.activate(true);
    });
}
