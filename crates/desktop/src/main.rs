//! The desktop app. The service and its agents run in this same process.

mod app;
mod mcp;
mod mode;
mod transcript;

use anyhow::Result;
use gpui_kit::component::TitleBar;
use gpui_kit::component::empty::{Empty, EmptyDescription, EmptyHeader, EmptyTitle};
use gpui_kit::*;
use service::Service;

fn main() -> Result<()> {
    // Agents, the database and the network run on tokio; the window runs on
    // the main thread. Entering the runtime here lets the window start work
    // on it, and tokio's channels carry the results back.
    let runtime = tokio::runtime::Runtime::new()?;
    let _entered = runtime.enter();
    let service = runtime.block_on(async {
        Service::open(&service::default_home()?, runner_core::chatgpt::http()).await
    });

    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            cx.activate(true);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::centered(None, size(px(1120.), px(760.)), cx)),
                window_min_size: Some(size(px(720.), px(480.))),
                ..TitleBar::window_options()
            };
            match service {
                Ok(service) => {
                    let quitting = service.clone();
                    cx.on_app_quit(move |_| {
                        let service = quitting.clone();
                        async move { service.shutdown().await }
                    })
                    .detach();
                    gpui_kit::open_window(options, cx, |window, cx| {
                        cx.new(|cx| app::App::new(service, window, cx))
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
