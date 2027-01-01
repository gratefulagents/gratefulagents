//! The user's terminals beside a run: their own shell, in the folder its
//! agent works in, as tabs of the panel. They are the user's alone. The agent
//! neither sees nor types in them, and nothing of them is kept. One that is
//! out of sight goes on, until it is closed, its run is deleted or the app
//! ends.

mod blocks;
mod colors;
mod keys;
mod screen;
mod view;

use std::path::PathBuf;

use gpui_kit::assets::IconName as Extra;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, IconName, Selectable as _, Sizable as _};
use gpui_kit::component::{h_flex, input};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::app::App;
use crate::runs::RunId;
use crate::terminal::view::{Ended, Terminal};
use crate::theme;

gpui_kit::actions!([ToggleTerminal, NewTerminal, CloseTerminal, Clear]);

/// The key context of a terminal.
const CONTEXT: &str = "Terminal";

/// The keys of the terminals. They come after all others, which would win over
/// them otherwise.
pub fn bind_keys(cx: &mut gpui_kit::App) {
    let here = Some(CONTEXT);
    cx.bind_keys([
        KeyBinding::new("ctrl-`", ToggleTerminal, None),
        KeyBinding::new("cmd-t", NewTerminal, here),
        KeyBinding::new("cmd-w", CloseTerminal, here),
        KeyBinding::new("cmd-k", Clear, here),
        KeyBinding::new("cmd-c", input::Copy, here),
        KeyBinding::new("cmd-v", input::Paste, here),
        KeyBinding::new("cmd-a", input::SelectAll, here),
        // These are for the shell.
        KeyBinding::new("escape", NoAction, here),
        KeyBinding::new("tab", NoAction, here),
        KeyBinding::new("shift-tab", NoAction, here),
    ]);
}

/// The terminals of one run.
#[derive(Default)]
pub struct Terminals {
    all: Vec<(Entity<Terminal>, Subscription)>,
    /// The one the user looked at last.
    at: usize,
    /// Whether the panel shows it, over what else it has.
    shown: bool,
}

impl App {
    /// The run shown and the folder it works in, if that is on this Mac.
    fn run_folder(&self, cx: &gpui_kit::App) -> Option<(RunId, PathBuf)> {
        // A project conversation has no checkout of its own.
        let run = self
            .shown_run(cx)
            .filter(|run| self.page.is_none() && !run.coordinator)?;
        Some((run.id.clone(), run.workspace.clone()?))
    }

    /// Those of the run shown, once it has any.
    pub(crate) fn terminals(&self, cx: &gpui_kit::App) -> Option<&Terminals> {
        self.terminals.get(&self.shown.as_ref()?.read(cx).run)
    }

    fn terminals_mut(&mut self, cx: &gpui_kit::App) -> Option<&mut Terminals> {
        self.terminals.get_mut(&self.shown.as_ref()?.read(cx).run)
    }

    /// The one the panel shows, if it shows one. Beside several panes there is
    /// no panel.
    pub(crate) fn shown_terminal(&self, cx: &gpui_kit::App) -> Option<&Entity<Terminal>> {
        let these = self.terminals(cx);
        let these = these.filter(|these| these.shown && !self.split())?;
        these.all.get(these.at).map(|(terminal, _)| terminal)
    }

    /// Show the terminal the user looked at last, or open a first one. If one
    /// is shown, hide it.
    pub(crate) fn toggle_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.shown_terminal(cx).is_some() {
            return self.hide_terminal(window, cx);
        }
        match self.terminals(cx).map(|these| these.at) {
            Some(at) => self.show_terminal(at, window, cx),
            None => self.new_terminal(window, cx),
        }
    }

    /// Open one more, in the folder of the run shown.
    pub(crate) fn new_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((run, folder)) = self.run_folder(cx) else {
            return;
        };
        let these = self.terminals.get(&run).into_iter();
        let names = these.flat_map(|these| &these.all);
        let names: Vec<_> = names.map(|(one, _)| one.read(cx).name.clone()).collect();
        let opened = Terminal::open(free_name(&names), &folder, window, cx);
        let Some(terminal) = self.done(opened, cx) else {
            return;
        };
        let of = run.clone();
        let ended = cx.subscribe_in(
            &terminal,
            window,
            move |this, one, _: &Ended, window, cx| {
                if one.read(cx).is_done() {
                    this.close_terminal(&of, one.entity_id(), window, cx);
                }
            },
        );
        let these = self.terminals.entry(run).or_default();
        these.all.push((terminal, ended));
        let last = these.all.len() - 1;
        self.show_terminal(last, window, cx);
    }

    fn show_terminal(&mut self, at: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.zoom_in(cx);
        if let Some(these) = self.terminals_mut(cx) {
            (these.at, these.shown) = (at, true);
        }
        if let Some(terminal) = self.shown_terminal(cx) {
            let focus = terminal.read(cx).focus.clone();
            focus.focus(window, cx);
        }
        self.make_room(window, cx);
        cx.notify();
    }

    /// Have the panel as it was without the terminal, which goes on.
    pub(crate) fn hide_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(focus) = self
            .shown_terminal(cx)
            .map(|one| one.read(cx).focus.clone())
        else {
            return;
        };
        if let Some(these) = self.terminals_mut(cx) {
            these.shown = false;
        }
        if focus.is_focused(window) {
            self.focus_again(window, cx);
        }
        cx.notify();
    }

    /// Close the one that is shown.
    fn close_shown(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let one = self.shown_terminal(cx).map(Entity::entity_id);
        let run = self.shown.as_ref().map(|shown| shown.read(cx).run.clone());
        if let (Some(one), Some(run)) = (one, run) {
            self.close_terminal(&run, one, window, cx);
        }
    }

    /// Close a terminal of `run`, which ends what runs in it.
    fn close_terminal(
        &mut self,
        run: &RunId,
        one: EntityId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(these) = self.terminals.get_mut(run) else {
            return;
        };
        let mut each = these.all.iter();
        let Some(at) = each.position(|(other, _)| other.entity_id() == one) else {
            return;
        };
        let (closed, _) = these.all.remove(at);
        these.at = next(these.at, at, these.all.len());
        if these.all.is_empty() {
            self.terminals.remove(run);
        }
        if closed.read(cx).focus.is_focused(window) {
            match self
                .shown_terminal(cx)
                .map(|one| one.read(cx).focus.clone())
            {
                Some(focus) => focus.focus(window, cx),
                None => self.focus_again(window, cx),
            }
        }
        cx.notify();
    }

    /// Have the keys and the menu for terminals work all over the window, and
    /// only where there can be any.
    pub(crate) fn hear_terminal_keys(&self, root: Div, cx: &mut Context<Self>) -> Div {
        if self.run_folder(cx).is_none() {
            return root;
        }
        root.on_action(cx.listener(|this, _: &ToggleTerminal, window, cx| {
            this.toggle_terminal(window, cx);
        }))
        .on_action(cx.listener(|this, _: &NewTerminal, window, cx| {
            this.new_terminal(window, cx);
        }))
        .on_action(cx.listener(|this, _: &CloseTerminal, window, cx| {
            this.close_shown(window, cx);
        }))
    }

    /// The button over a run that shows its terminal, or hides it.
    pub(crate) fn render_terminal_button(&self, cx: &mut Context<Self>) -> Option<Button> {
        self.run_folder(cx)?;
        let shown = self.shown_terminal(cx).is_some();
        let label = match self.terminals(cx) {
            Some(_) if shown => "Hide the terminal",
            Some(_) => "Show the terminal",
            None => "Open a terminal",
        };
        let button = Button::new("toggle-terminal")
            .ghost()
            .small()
            .selected(shown)
            .icon(theme::icon(Extra::SquareTerminal, cx).small())
            .accessibility_label(label)
            .tooltip_with_action(label, &ToggleTerminal, None)
            .on_click(cx.listener(|this, _, window, cx| this.toggle_terminal(window, cx)));
        Some(button)
    }

    /// The tabs over the panel of a run with terminals: one for what the panel
    /// has otherwise, and one for each of them.
    pub(crate) fn render_tabs(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let these = self.terminals(cx)?;
        let run = self.shown.as_ref()?.read(cx).run.clone();
        let at = these.shown.then_some(these.at);
        let overview = tab("tab-overview".into(), "Overview".into(), at.is_none(), cx)
            .child("Overview")
            .on_click(cx.listener(|this, _, window, cx| this.open_panel(window, cx)))
            .test_support();
        let each = these.all.iter().enumerate();
        let tabs = each.map(|(index, (one, _))| {
            let (name, id) = (one.read(cx).name.clone(), one.entity_id());
            let run = run.clone();
            let close = Button::new(("close-terminal", id))
                .ghost()
                .xsmall()
                .mr(px(-5.))
                .icon(theme::icon(IconName::Close, cx))
                .accessibility_label(format!("Close {name}"))
                .tooltip_with_action("Close it, and end what runs in it", &CloseTerminal, None)
                .on_click(cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.close_terminal(&run, id, window, cx);
                }));
            tab(
                ("tab-terminal", id).into(),
                name.clone(),
                at == Some(index),
                cx,
            )
            .child(theme::icon(Extra::SquareTerminal, cx))
            .child(name)
            .child(close)
            .on_click(cx.listener(move |this, _, window, cx| this.show_terminal(index, window, cx)))
            .test_support()
        });
        let new = Button::new("new-terminal")
            .ghost()
            .xsmall()
            .ml(px(2.))
            .icon(theme::icon(IconName::Plus, cx))
            .accessibility_label("New terminal")
            .tooltip_with_action("New terminal", &NewTerminal, Some(CONTEXT))
            .on_click(cx.listener(|this, _, window, cx| this.new_terminal(window, cx)));
        let tabs: Vec<_> = tabs.collect();
        let row = h_flex()
            .id("panel-tabs")
            .role(Role::TabList)
            .flex_none()
            .h(px(40.))
            // So that the words on the first one start where all else does.
            .px(px(13.5))
            .gap(px(4.))
            .overflow_x_scroll()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(overview)
            .children(tabs)
            .child(new);
        Some(row.into_any_element())
    }
}

/// A tab over the panel, `shown` or not.
fn tab(id: ElementId, name: SharedString, shown: bool, cx: &gpui_kit::App) -> Stateful<Div> {
    let theme = cx.theme();
    h_flex()
        .id(id)
        .role(Role::Tab)
        .aria_label(name)
        .aria_selected(shown)
        .tab_index(0)
        .flex_none()
        .h(px(26.))
        .px(px(8.))
        .gap(px(6.))
        .rounded(theme.radius)
        .border_1()
        .border_color(transparent_black())
        .text_sm()
        .map(|this| match shown {
            true => this.bg(theme.accent).text_color(theme.foreground),
            false => this
                .text_color(theme.muted_foreground)
                .hover(|this| this.bg(theme.list_hover)),
        })
        .focus_visible(|this| this.border_color(theme.ring))
}

/// What one more terminal is called beside those with `names`.
fn free_name(names: &[SharedString]) -> SharedString {
    let numbered = (2..).map(|number| SharedString::from(format!("Terminal {number}")));
    let mut each = std::iter::once("Terminal".into()).chain(numbered);
    each.find(|name| !names.contains(name)).unwrap_or_default()
}

/// Which terminal to go on with after the one at `closed` was closed, out of
/// the `left` ones, when it was the one at `at`: itself, or if it is the one
/// that was closed, the one after it, or before it if it was the last.
fn next(at: usize, closed: usize, left: usize) -> usize {
    match closed < at || at == left {
        true => at.saturating_sub(1),
        false => at,
    }
}

#[cfg(test)]
mod tests {
    use super::{free_name, next};

    #[test]
    fn a_new_terminal_gets_the_first_name_that_is_free() {
        assert_eq!(free_name(&[]), "Terminal");
        assert_eq!(free_name(&["Terminal".into()]), "Terminal 2");
        let names = ["Terminal".into(), "Terminal 3".into()];
        assert_eq!(free_name(&names), "Terminal 2");
        assert_eq!(free_name(&["Terminal 2".into()]), "Terminal");
    }

    #[test]
    fn closing_one_goes_on_with_the_one_beside_it() {
        // Another one was closed: the same one is still shown.
        assert_eq!(next(2, 0, 2), 1);
        assert_eq!(next(0, 1, 1), 0);
        // It was itself: the next one, or the one before if there is none.
        assert_eq!(next(1, 1, 2), 1);
        assert_eq!(next(2, 2, 2), 1);
        assert_eq!(next(0, 0, 0), 0);
    }
}
