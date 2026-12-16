//! The desktop app. The service and its agents run in this same process.

mod app;
mod cloud;
mod git;
mod keychain;
mod plugins;
mod repository;
mod runs;
mod settings;
mod setup;
mod share;
#[cfg(test)]
mod testing;
mod transcript;

use std::sync::Arc;

use anyhow::Result;
use gpui_kit::component::TitleBar;
use gpui_kit::component::empty::{Empty, EmptyDescription, EmptyHeader, EmptyTitle};
use gpui_kit::*;
use service::Service;

use crate::cloud::Cloud;
use crate::runs::Runs;

// The app's own icons, beside the components'.
gpui_kit::assets::icon_assets!(
    Icons,
    [
        BookOpen,
        Cloud,
        CloudOff,
        GitBranch,
        Laptop,
        Plug,
        SquareTerminal
    ]
);

struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> Result<Option<std::borrow::Cow<'static, [u8]>>> {
        if let Some(logo) = plugins::logo(path) {
            return Ok(Some(logo.into()));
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

fn main() -> Result<()> {
    // Agents, the database and the network run on tokio; the window runs on
    // the main thread. Entering the runtime here lets the window start work
    // on it, and tokio's channels carry the results back.
    let runtime = tokio::runtime::Runtime::new()?;
    let _entered = runtime.enter();
    let runs = runtime.block_on(async {
        let home = service::default_home()?;
        let service = Service::open(&home, runner_core::chatgpt::http()).await?;
        let cloud = Cloud::open(&home, service.clone(), keychain(&home));
        anyhow::Ok(Runs::new(service, cloud))
    });

    gpui_kit::application().with_assets(Assets).run(move |cx| {
        gpui_kit::init(cx);
        cx.activate(true);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::centered(None, size(px(1120.), px(760.)), cx)),
            window_min_size: Some(size(px(720.), px(480.))),
            ..TitleBar::window_options()
        };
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

/// Where the server's install token is kept. A scripted app keeps it in its
/// own folder, away from the user's keychain.
fn keychain(home: &std::path::Path) -> Arc<dyn keychain::Keychain> {
    #[cfg(all(feature = "driver", debug_assertions))]
    if std::env::var_os("GPUI_KIT_DRIVER").is_some() {
        return Arc::new(keychain::Fake::in_file(
            home.join("keychain-for-tests.json"),
        ));
    }
    let _ = home;
    Arc::new(keychain::System)
}

/// Shown when there is nothing to work with.
struct Failed(SharedString);

impl Render for Failed {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().size_full().child(TitleBar::new()).child(
            Empty::new().header(
                EmptyHeader::new()
                    .title(EmptyTitle::new().child("Grateful could not start"))
                    .description(EmptyDescription::new().child(self.0.clone())),
            ),
        )
    }
}
