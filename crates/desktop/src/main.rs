//! The desktop app. Its runs work in a process of its own, which outlasts
//! it: this program again, started with [`BACKGROUND`].

mod accounts;
mod app;
mod automations;
mod cloud;
mod commands;
#[cfg(target_os = "macos")]
mod computer;
mod copies;
mod drafts;
mod environments;
mod finder;
mod folders;
mod fuzzy;
mod git;
mod github;
mod images;
mod import;
mod layout;
mod light;
#[cfg(target_os = "macos")]
mod mac_window;
mod manage;
mod mention;
mod notify;
mod panel;
mod panes;
mod patch;
mod picker;
mod plugins;
mod preview;
mod projects;
mod pulls;
mod question;
mod queue;
mod remote;
mod repository;
mod review;
mod runs;
mod settings;
mod setup;
mod share;
mod ship;
mod sidebar;
mod slack;
mod subagents;
mod sync;
mod terminal;
#[cfg(test)]
mod testing;
mod theme;
mod tool;
mod transcript;
mod undo;
#[cfg(target_os = "macos")]
mod update;
mod usage;

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use gpui_kit::component::{ActiveTheme as _, StyledExt as _, TitleBar, input, v_flex};
use gpui_kit::*;
use service::Service;

use crate::cloud::Cloud;
use crate::runs::Runs;

const APP_NAME: &str = env!("CARGO_BIN_NAME");

// The app's own icons, beside the components'.
gpui_kit::assets::icon_assets!(
    Icons,
    [
        AppWindow,
        Ban,
        BellOff,
        BookOpen,
        BookmarkPlus,
        Bot,
        Circle,
        CircleDashed,
        CircleDot,
        CircleGauge,
        CircleStop,
        Clock,
        Cloud,
        CloudOff,
        Columns2,
        Compass,
        FileDiff,
        FileInput,
        FolderGit2,
        FlaskConical,
        GitBranch,
        GitBranchPlus,
        GitCompare,
        GitPullRequest,
        Image,
        ImageOff,
        ImagePlus,
        ListTodo,
        Laptop,
        LayoutGrid,
        Lock,
        Maximize2,
        MessageSquare,
        MessageSquareText,
        MessagesSquare,
        Minimize2,
        Monitor,
        Pencil,
        Plug,
        RotateCcwClock,
        ShieldAlert,
        ShieldCheck,
        Smartphone,
        SquareDashed,
        SquarePen,
        SquareTerminal
    ]
);

struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> Result<Option<std::borrow::Cow<'static, [u8]>>> {
        if let Some(logo) = plugins::logo(path) {
            return Ok(Some(logo.into()));
        }
        if path == "logo.png" {
            // Orbit at twice the 44-point size, so its fine lines stay sharp.
            return Ok(Some(include_bytes!("../logo.png").into()));
        }
        if path == "light.svg" {
            return Ok(Some(include_bytes!("../light.svg").into()));
        }
        match Icons.load(path)? {
            Some(icon) => Ok(Some(icon)),
            None => gpui_kit::assets::Assets.load(path),
        }
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut all = gpui_kit::assets::Assets.list(path)?;
        all.extend(Icons.list(path)?);
        Ok(all)
    }
}

/// What starts this program as the process the runs work in, followed by the
/// data folder. An older build starts a newer one so too, so this stays.
const BACKGROUND: &str = "--background";

fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let first = args.next();
    if first.as_deref() == Some(OsStr::new(BACKGROUND)) {
        let home = args
            .next()
            .map(PathBuf::from)
            .context("no data folder given")?;
        return background(&home);
    }
    // Agents, the database and the network run on tokio; the window runs on
    // the main thread. Entering the runtime here lets the window start work
    // on it, and tokio's channels carry the results back.
    let runtime = tokio::runtime::Runtime::new()?;
    let _entered = runtime.enter();
    let runs = runtime.block_on(async {
        let home = service::default_home()?;
        let service = attach(&home, first.as_deref()).await?;
        let cloud = Cloud::open(&home, service.clone()).await;
        anyhow::Ok(Runs::new(service, cloud))
    });

    gpui_kit::application().with_assets(Assets).run(move |cx| {
        gpui_kit::init(cx);
        #[cfg(target_os = "macos")]
        {
            notify::dock_icon(include_bytes!("../icon.png"));
            update::init(cx);
        }
        theme::init(&service::default_home().unwrap_or_default(), cx);
        bind_keys(cx);
        menus(false, cx);
        cx.activate(true);
        let mut options = WindowOptions {
            window_bounds: Some(WindowBounds::centered(None, size(px(1180.), px(780.)), cx)),
            window_min_size: Some(size(px(720.), px(480.))),
            ..TitleBar::window_options()
        };
        if let Some(titlebar) = &mut options.titlebar {
            titlebar.title = Some(APP_NAME.into());
            titlebar.traffic_light_position = Some(point(px(15.), px(15.)));
        }
        match runs {
            Ok(runs) => {
                let quitting = runs.service().clone();
                cx.on_app_quit(move |_| {
                    let service = quitting.clone();
                    async move { service.shutdown().await }
                })
                .detach();
                gpui_kit::open_window(options, cx, |window, cx| {
                    cx.new(|cx| app::App::new(runs, window, cx))
                })
                .detach_and_log_err(cx);
            }
            Err(error) => {
                let error = format!("{error:#}").into();
                gpui_kit::open_window(options, cx, |_, cx| cx.new(|_| Failed(error)))
                    .detach_and_log_err(cx);
            }
        }
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
    });
    Ok(())
}

async fn attach(home: &Path, first: Option<&OsStr>) -> Result<Service> {
    // A scripted window now uses the same credential files as a normal one.
    #[cfg(all(feature = "driver", debug_assertions))]
    anyhow::ensure!(
        std::env::var_os("GPUI_KIT_DRIVER").is_none()
            || (std::env::var_os("GRATEFUL_HOME").is_some() && home.is_absolute()),
        "Set GRATEFUL_HOME to a separate data folder before using the desktop driver."
    );
    // The test owns the background service. Never replace it with a live one,
    // or send even the window's usage and model-list requests to a provider.
    if first == Some(OsStr::new("--dogfood")) {
        #[cfg(all(feature = "driver", debug_assertions))]
        {
            anyhow::ensure!(
                std::env::var("GPUI_KIT_DRIVER").as_deref() == Ok("stdin")
                    && std::env::var_os("GRATEFUL_HOME").is_some()
                    && home.is_absolute()
                    && home.join("dogfood").is_file(),
                "The desktop test needs its own data folder and the stdin driver."
            );
            let model = rig_core::test_utils::RecordingHttpClient::new(
                r#"{"models":[{"slug":"gpt-test","display_name":"Test","visibility":"list"},
                    {"slug":"gpt-lab","display_name":"Lab","visibility":"list",
                     "supported_reasoning_levels":[{"effort":"low"},{"effort":"very_high"}]}],
                    "rate_limit":{
                        "primary_window":{"used_percent":36,"limit_window_seconds":18000,"reset_after_seconds":7200},
                        "secondary_window":{"used_percent":12,"limit_window_seconds":604800,"reset_after_seconds":345600}
                    }}"#,
            );
            let http = rig_core::http_client::DynHttpClient::new(model);
            return Service::attach(home, http, || anyhow::bail!("Test service stopped")).await;
        }
        #[cfg(not(all(feature = "driver", debug_assertions)))]
        anyhow::bail!("The desktop test needs a debug build with the driver feature.");
    }
    // The app works without it: it starts the next process itself while open.
    if let Err(error) = service::offer_background(home) {
        eprintln!("Could not put the new background process in place: {error:#}");
    }
    let background = home.to_owned();
    let start = move || {
        let args = [OsStr::new(BACKGROUND), background.as_os_str()];
        service::start_background(&background, &args)
    };
    let service = Service::attach(home, runner_core::model::http()?, start).await?;
    #[cfg(target_os = "macos")]
    if mac_window::available() {
        service.offer_windows();
    }
    Ok(service)
}

/// Work on the runs in `home`, with no window, while there is anything to do.
fn background(home: &Path) -> Result<()> {
    loop {
        let runtime = tokio::runtime::Runtime::new()?;
        let http = runner_core::model::http()?;
        let serving = service::serve_with_slack(
            home,
            http,
            service::LINGER,
            cloud::tokens_from,
            service::Credentials::new(home),
        );
        let served = runtime.block_on(serving);
        if let Ok(true) = served {
            let args = [OsStr::new(BACKGROUND), home.as_os_str()];
            // Go on as this build if it cannot, rather than leave Slack and
            // phones with nobody.
            eprintln!("{:#}", service::hand_over(home, &args));
            continue;
        }
        if let Err(error) = &served {
            eprintln!("{error:#}");
        }
        return served.map(drop);
    }
}

gpui_kit::actions!([Quit]);

/// The keys that work anywhere.
fn bind_keys(cx: &mut App) {
    app::bind_keys(cx);
    panes::bind_keys(cx);
    cx.bind_keys([
        KeyBinding::new("cmd-q", Quit, None),
        KeyBinding::new("cmd-,", accounts::OpenSettings, None),
        KeyBinding::new("cmd-w", accounts::CloseSettings, Some("Settings")),
        KeyBinding::new("escape", accounts::CloseSettings, Some("Settings")),
    ]);
    terminal::bind_keys(cx);
    preview::bind_keys(cx);
    cx.on_action(|_: &Quit, cx| cx.quit());
}

/// The menu bar, with what there is to do with `panes` if the user has them.
pub(crate) fn menus(panes: bool, cx: &mut App) {
    let mut app = vec![MenuItem::action("Settings…", accounts::OpenSettings)];
    #[cfg(target_os = "macos")]
    if cx.has_global::<update::Updater>() {
        app.push(MenuItem::action(
            "Check for Updates…",
            update::CheckForUpdates,
        ));
    }
    app.extend([
        MenuItem::separator(),
        MenuItem::action("Quit gratefulagents", Quit),
    ]);
    let mut view = vec![
        MenuItem::action("Show or Hide the Sidebar", app::ToggleSidebar),
        MenuItem::action("Show or Hide the Panel", app::TogglePanel),
        MenuItem::action("Show or Hide the Terminal", terminal::ToggleTerminal),
    ];
    if panes {
        view.extend(panes::menu());
    }
    cx.set_menus([
        Menu::new(APP_NAME).items(app),
        Menu::new("Run").items([
            MenuItem::action("New Run", app::NewRun),
            MenuItem::action("Find a Run…", app::FindRun),
            MenuItem::separator(),
            MenuItem::action("Stop", app::Stop),
            MenuItem::separator(),
            MenuItem::action("Rename…", manage::RenameRun),
            MenuItem::action("Delete…", manage::DeleteRun),
        ]),
        Menu::new("Edit").items([
            MenuItem::os_action("Undo", input::Undo, OsAction::Undo),
            MenuItem::os_action("Redo", input::Redo, OsAction::Redo),
            MenuItem::separator(),
            MenuItem::os_action("Cut", input::Cut, OsAction::Cut),
            MenuItem::os_action("Copy", input::Copy, OsAction::Copy),
            MenuItem::os_action("Paste", input::Paste, OsAction::Paste),
            MenuItem::os_action("Select All", input::SelectAll, OsAction::SelectAll),
        ]),
        Menu::new("View").items(view),
    ]);
}

/// Shown when there is nothing to work with.
struct Failed(SharedString);

impl Render for Failed {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let why = theme::block("why", self.0.clone(), px(220.), cx).max_w(px(560.));
        v_flex()
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(TitleBar::new().h(theme::BAR))
            .child(
                v_flex()
                    .flex_1()
                    .items_center()
                    .justify_center()
                    .px_6()
                    .pb(theme::BAR)
                    .gap_4()
                    .child(theme::logo(px(44.)))
                    .child(
                        div()
                            .text_size(px(20.))
                            .font_semibold()
                            .child("gratefulagents could not start"),
                    )
                    .child(why),
            )
    }
}
