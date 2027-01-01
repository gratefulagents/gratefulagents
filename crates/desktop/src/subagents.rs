//! How the subagents of a run are drawn, which [`runner_core::told`] tells of.

use gpui_kit::assets::IconName as Extra;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex};
use gpui_kit::*;
pub use runner_core::told::subagents::*;

use crate::theme::{self, Spinner};

/// The sign of where one stands: waiting, at work, done, failed or ended. Only
/// that of one at work has a color and moves, so it is found at a glance.
pub fn glyph(state: &State, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let icon = |icon: Icon, color: Hsla| icon.xsmall().text_color(color).into_any_element();
    let sign = match state {
        State::Waiting => icon(Icon::new(Extra::CircleDashed), theme.muted_foreground),
        State::Working => div()
            .text_color(theme.blue)
            .child(Spinner::new().xsmall())
            .into_any_element(),
        State::Done => icon(Icon::new(IconName::Check), theme.muted_foreground),
        State::Failed(_) => icon(Icon::new(IconName::CircleX), theme.danger),
        State::Ended(_) => icon(Icon::new(Extra::CircleStop), theme.muted_foreground),
    };
    div()
        .flex()
        .flex_none()
        .w(px(14.))
        .justify_center()
        .child(sign)
        .into_any_element()
}

/// What one says of where it stands, in a line that gives way at its end.
pub fn told(told: &Told, cx: &App) -> Div {
    let theme = cx.theme();
    let words = div().child(SharedString::from(told.words.clone()));
    let words = match told.code {
        Some(_) => words.flex_none(),
        None => words.min_w_0().truncate(),
    };
    h_flex()
        .min_w_0()
        .gap_1()
        .text_color(match told.failed {
            true => theme.danger,
            false => theme.muted_foreground,
        })
        .child(words)
        .children(told.code.clone().map(|code| {
            let code = theme::mono(cx).child(SharedString::from(code));
            let code = code.min_w_0().truncate();
            code.text_color(theme.muted_foreground)
        }))
}
