//! A page the agent made, such as a mockup of a screen, as the panel shows it.
//! It opens by itself when the agent shows it, and from its row in the
//! conversation.

#[cfg(target_os = "macos")]
mod web;

use anyhow::Context as _;
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::*;
use runner_core::page::cut_off;

use crate::app::App;
use crate::theme;
use web::Web;

/// The key context of the page itself.
const CONTEXT: &str = "Page";

/// How many frames a page's view outlasts it.
const LEAVES: u8 = 3;

/// Once the user has clicked into a page, Esc is for what it has open. This
/// comes after all other keys, which would win over it otherwise.
pub fn bind_keys(cx: &mut gpui_kit::App) {
    cx.bind_keys([KeyBinding::new("escape", NoAction, Some(CONTEXT))]);
}

/// A page that a call showed.
#[derive(Clone)]
pub struct Page {
    pub call: String,
    pub title: SharedString,
    /// The file it was in.
    pub path: SharedString,
    /// All of it, as it was then.
    pub html: SharedString,
}

/// The page that is open.
pub struct Preview {
    pub page: Page,
    web: Option<Web>,
}

impl Preview {
    pub fn new(page: Page, window: &mut Window, cx: &mut gpui_kit::App) -> Self {
        let web = Web::new(window, cx);
        let this = Self { page, web };
        this.start();
        this
    }

    /// Show `page` instead. One that is the same goes on as it is.
    pub fn turn_to(&mut self, page: Page, cx: &mut Context<Self>) {
        let same = self.page.html == page.html;
        self.page = page;
        if !same {
            self.start();
        }
        cx.notify();
    }

    /// Have the page start from its beginning.
    pub fn start(&self) {
        if let Some(web) = &self.web {
            web.load(&cut_off(&self.page.html));
        }
    }
}

impl Render for Preview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(web) = &self.web else {
            return theme::note(cx)
                .px_6()
                .py(px(14.))
                .child("This computer cannot show it here. Open it in the browser instead.")
                .into_any_element();
        };
        web.look(cx.theme().is_dark());
        let view = web.view();
        view.set_background(cx.theme().background, cx);
        div()
            .id("page")
            .role(Role::WebView)
            .aria_label(self.page.title.clone())
            .key_context(CONTEXT)
            .size_full()
            .child(view)
            .test_support()
            .into_any_element()
    }
}

impl App {
    /// The view of a page that is no longer shown, under all else for a few
    /// frames. The window is black behind it, and turns so before the first
    /// frame without it is on the screen.
    pub(crate) fn render_leaving(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let shown = self.panel_shown && self.shown_terminal(cx).is_none();
        let open = self.preview.as_ref().filter(|_| shown);
        let view = open.and_then(|open| open.read(cx).web.as_ref().map(Web::view));
        if let Some(view) = view {
            self.leaving = Some((view, LEAVES));
            return None;
        }
        let (view, frames) = self.leaving.take()?;
        if frames > 1 {
            self.leaving = Some((view.clone(), frames - 1));
        }
        window.request_animation_frame();
        Some(div().absolute().size(px(1.)).child(view))
    }

    /// Open the page that is open in the user's browser, where it is as cut
    /// off as a browser allows.
    pub(crate) fn preview_in_browser(&mut self, cx: &mut Context<Self>) {
        let Some(preview) = &self.preview else {
            return;
        };
        let page = cut_off(&preview.read(cx).page.html);
        // In our own data, where no command of an agent's can change it.
        let file = self.home.join("page.html");
        let opened = std::fs::write(&file, page)
            .context("The page could not be written to a file for the browser")
            .map(|()| web::open(&file, cx));
        self.done(opened, cx);
    }
}

/// Elsewhere there is no web view to show it in yet.
#[cfg(not(target_os = "macos"))]
mod web {
    use std::path::Path;

    use gpui_kit::{App, NativeView, Window};

    pub enum Web {}

    impl Web {
        pub fn new(_: &mut Window, _: &mut App) -> Option<Self> {
            None
        }

        pub fn load(&self, _: &str) {
            match *self {}
        }

        pub fn look(&self, _: bool) {
            match *self {}
        }

        pub fn view(&self) -> NativeView {
            match *self {}
        }
    }

    pub fn open(file: &Path, cx: &App) {
        cx.open_with_system(file);
    }
}
