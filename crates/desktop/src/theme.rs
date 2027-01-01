//! How the app looks, in one place. `theme.json` holds the colors, corners
//! and font sizes of the dark and the light look; here are the measures and
//! the pieces every screen shares.
//!
//! The look is near black, with hairlines rather than boxes and grey text
//! with white for what matters. There is one accent, amber, and it means one
//! thing: this needs you. A soft blue says only that subagents work, on the
//! chip over the message box and in the light round the window while nothing
//! else does: `base.blue` and `base.blue.light`.
//!
//! What is nearer to the user is lighter. At the bottom is the desk, `sidebar`,
//! with the lists of a window right on it. All else is on a [`sheet`] over it,
//! `background`. In that, code and output are let in, in a [`well`]; rows that
//! belong together may stand on a [`card`]; and what floats over everything,
//! as the message box and menus do, is a `popover` with a [`lift`]. Nothing
//! else gets a shadow, and no card stands on another.
//!
//! Corners are as round as what they are on is large: `radius` for what is
//! clicked, code and rows, `radius_lg` for cards and menus.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, IconNamed as _, Sizable, Size as Scale, StyledExt as _,
    Theme, ThemeMode, ThemeSet, h_flex, v_flex,
};
use gpui_kit::*;

/// The row at the top of the window, beside the window's own buttons.
pub const BAR: Pixels = px(44.);
/// The desk that is seen round the sheet.
pub const EDGE: Pixels = px(8.);
/// Where the inside of the sheet starts: under its line.
pub const TOP: Pixels = px(9.);
/// Where the window's own buttons are: in the middle of the row at the top of
/// the sheet.
pub const BUTTONS: Point<Pixels> = point(px(19.), px(24.));
pub const SIDEBAR: Pixels = px(248.);
/// How wide text is set, so a line stays easy to follow.
pub const COLUMN: Pixels = px(760.);
/// What an agent writes, a little larger than the rest of the window.
pub const READING: Pixels = px(14.);
/// Notes, hints and times.
pub const SMALL: Pixels = px(12.);

/// Where the choice between dark and light is kept: one word in a file.
struct Choice(PathBuf);

impl Global for Choice {}

/// Use our colors, dark unless the user chose light.
pub fn init(home: &Path, cx: &mut App) {
    let set: ThemeSet = serde_json::from_str(include_str!("theme.json")).expect("our own file");
    let [dark, light] = set.themes.try_into().expect("a dark and a light look");
    let file = home.join("appearance");
    let mode = match std::fs::read_to_string(&file) {
        Ok(chosen) if chosen.trim() == "light" => ThemeMode::Light,
        _ => ThemeMode::Dark,
    };
    cx.set_global(Choice(file));
    Theme::update(cx, |theme| {
        theme.dark_theme = Rc::new(dark);
        theme.light_theme = Rc::new(light);
        // A line inside the edge, which a list that scrolls cannot cut off.
        theme.focus_ring = false;
    });
    Theme::change(mode, None, cx);
}

/// Go from dark to light or back, from now on.
pub fn switch(cx: &mut App) -> std::io::Result<()> {
    let mode = match cx.theme().is_dark() {
        true => ThemeMode::Light,
        false => ThemeMode::Dark,
    };
    Theme::change(mode, None, cx);
    let file = &cx.global::<Choice>().0;
    if let Some(folder) = file.parent() {
        std::fs::create_dir_all(folder)?;
    }
    std::fs::write(file, mode.name())
}

pub fn logo(size: Pixels) -> Img {
    img("logo.png").flex_none().size(size)
}

/// What the work in a window is on. It takes the room that the lists beside
/// it leave. GPUI does not cut its corners out of what is in it, so nothing
/// that reaches them has a background of its own.
pub fn sheet(cx: &App) -> Div {
    let theme = cx.theme();
    v_flex()
        .flex_1()
        .min_w_0()
        .m(EDGE)
        .rounded(theme.radius_lg)
        .border_1()
        .border_color(theme.border)
        .bg(theme.background)
        .overflow_hidden()
}

/// The inside of the sheet, with a list `beside` wide to the left of it.
pub fn inside(window: &Window, beside: Pixels) -> Bounds<Pixels> {
    let all = window.viewport_size();
    let left = beside.max(EDGE) + TOP - EDGE;
    Bounds {
        origin: point(left, TOP),
        size: size(all.width - left - TOP, all.height - TOP * 2.),
    }
}

/// What rows that belong together stand on.
pub fn card(cx: &App) -> Div {
    let theme = cx.theme();
    v_flex()
        .w_full()
        .rounded(theme.radius_lg)
        .border_1()
        .border_color(theme.border)
        .bg(theme.group_box)
}

/// Behind code, output and what else is read letter by letter.
pub fn well(cx: &App) -> Hsla {
    let theme = cx.theme();
    let code = theme.highlight_theme.style.editor_background;
    code.unwrap_or(theme.background)
}

/// The shadow of what floats over the sheet.
pub fn lift(cx: &App) -> Vec<BoxShadow> {
    let ink = match cx.theme().is_dark() {
        true => 0.36,
        false => 0.07,
    };
    let shadow = |down: f32, soft: f32, ink: f32| {
        BoxShadow::new(px(0.), px(down), black().opacity(ink)).blur_radius(px(soft))
    };
    vec![shadow(1., 1.5, ink), shadow(8., 14., ink * 0.8)]
}

/// The frame of a list that a button opens over the page. What is behind the
/// kit's own edge can be seen through it.
pub fn over<T: Styled>(list: T, cx: &App) -> T {
    let theme = cx.theme();
    list.p_0()
        .rounded(theme.radius_lg)
        .border_1()
        .border_color(theme.border)
        .shadow(lift(cx))
        .overflow_hidden()
}

/// How round what fills such a frame is, as GPUI does not cut its corners out.
pub fn filling(cx: &App) -> Pixels {
    cx.theme().radius_lg - px(1.)
}

/// That something is at work. GPUI turns it in the picture it already has, as
/// it moves the [light](crate::light), and every spinner at once. The kit's own
/// draws the whole window again with every refresh of the screen, which leaves
/// a slow build no time to take in anything new.
#[derive(IntoElement)]
pub struct Spinner(Scale);

impl Spinner {
    pub fn new() -> Self {
        Self(Scale::default())
    }
}

impl Sizable for Spinner {
    fn with_size(self, size: impl Into<Scale>) -> Self {
        Self(size.into())
    }
}

impl RenderOnce for Spinner {
    fn render(self, window: &mut Window, _: &mut App) -> impl IntoElement {
        // Twelve times a second, each time a third of the way to the next spoke.
        let turning =
            TimedTransformation::rotation(Duration::from_secs(2), Transformation::default())
                .with_max_fps(12.);
        let spinner = svg()
            .path(IconName::Loader.path())
            .flex_none()
            .text_color(window.text_style().color)
            .with_timed_transformation(turning);
        // As large as the icons beside it.
        match self.0 {
            Scale::XSmall => spinner.size_3(),
            Scale::Small => spinner.size_3p5(),
            Scale::Medium => spinner.size_4(),
            Scale::Large => spinner.size_6(),
            Scale::Size(size) => spinner.size(size),
        }
    }
}

/// How high a row of text to be read letter by letter is.
const BLOCK_ROW: Pixels = px(18.);
/// The room over and under such text in its box, and beside it.
const BLOCK_PADDING: Pixels = px(8.);
const BLOCK_SIDE: Pixels = px(12.);
/// How much of its color is behind the word on a chip.
const TINT: f32 = 0.1;

/// Quiet text: notes, hints and times.
pub fn note(cx: &App) -> Div {
    div()
        .text_size(SMALL)
        .text_color(cx.theme().muted_foreground)
}

/// What a group of rows is called, over them.
pub fn label(text: impl Into<SharedString>, cx: &App) -> Div {
    note(cx).font_medium().child(text.into())
}

/// Text to be read letter by letter: commands, paths, settings, output.
pub fn mono(cx: &App) -> Div {
    let theme = cx.theme();
    div()
        .font_family(theme.mono_font_family.clone())
        .text_size(theme.mono_font_size)
        .line_height(BLOCK_ROW)
}

/// A box around `text` to be read letter by letter, at most `height` high.
/// `id` keeps its place when it is scrolled.
pub fn block(id: impl Into<ElementId>, text: SharedString, height: Pixels, cx: &App) -> Div {
    measured(id, text, height, |_, _| {}, cx)
}

/// Such a box, which tells `tell` how high its text is, all of it, each time
/// it is laid out.
fn measured(
    id: impl Into<ElementId>,
    text: SharedString,
    height: Pixels,
    tell: impl Fn(Pixels, &mut App) + 'static,
    cx: &App,
) -> Div {
    framed(cx).child(lines(id, text, height, BLOCK_SIDE, tell, cx))
}

/// The box alone, for text in more than one part.
pub fn framed(cx: &App) -> Div {
    let theme = cx.theme();
    div()
        .w_full()
        .overflow_hidden()
        .rounded(theme.radius)
        .border_1()
        .border_color(theme.border)
        .bg(well(cx))
}

/// One part of it, which leaves `end` free beside its text.
pub fn lines(
    id: impl Into<ElementId>,
    text: SharedString,
    height: Pixels,
    end: Pixels,
    tell: impl Fn(Pixels, &mut App) + 'static,
    cx: &App,
) -> impl IntoElement {
    mono(cx)
        .w_full()
        .pl(BLOCK_SIDE)
        .pr(end)
        .py(BLOCK_PADDING)
        .on_children_prepainted(move |children, _, cx| {
            if let Some(text) = children.first() {
                tell(text.size.height, cx);
            }
        })
        .child(unbroken(&text))
        .max_h(height)
        .overflow_y_scrollbar()
        .id(id)
}

/// `text` as it is drawn letter by letter: it wraps at its spaces only, or
/// where a word is longer than the box. GPUI also wraps after a hyphen or a
/// slash, and then `rm -rf /` at the end of a row could go on in the next.
/// What the agent wrote has none of the joiners this adds, as
/// [`visible`](runner_core::tools::visible) spells them out.
pub(crate) fn unbroken(text: &str) -> SharedString {
    const JOINER: char = '\u{2060}';
    let mut joined = String::with_capacity(text.len() + text.len() / 4);
    let mut rest = text.chars().peekable();
    while let Some(letter) = rest.next() {
        joined.push(letter);
        let goes_on = |next: &char| *next != letter && !next.is_whitespace();
        if letter.is_ascii_punctuation() && rest.peek().is_some_and(goes_on) {
            joined.push(JOINER);
        }
    }
    joined.into()
}

/// A box like [`block`], which says so when there is more to read in it than
/// it shows.
#[derive(IntoElement)]
pub struct Whole {
    pub id: SharedString,
    pub text: SharedString,
    pub height: Pixels,
}

impl RenderOnce for Whole {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self { id, text, height } = self;
        // How many rows there are, if they do not all fit.
        let unseen = window.use_keyed_state(format!("unseen-{id}"), cx, |_, _| None);
        let rows = *unseen.read(cx);
        let tell = move |text: Pixels, cx: &mut App| {
            let fits = text + BLOCK_PADDING * 2. <= height + px(0.5);
            let rows = (!fits).then(|| (text / BLOCK_ROW).round() as usize);
            set(&unseen, rows, cx);
        };
        v_flex()
            .w_full()
            .gap(px(6.))
            .child(measured(id, text, height, tell, cx))
            .children(rows.map(|rows| more(rows, cx)))
    }
}

/// Said under a box that shows only some of its `rows`.
pub fn more(rows: usize, cx: &App) -> Div {
    note(cx).child(format!("Scroll in the box to read all {rows} rows."))
}

/// Keep `value`, and draw again only if it is new.
pub fn set<T: PartialEq + 'static>(state: &Entity<T>, value: T, cx: &mut App) {
    if *state.read(cx) != value {
        state.update(cx, |state, cx| {
            *state = value;
            cx.notify();
        });
    }
}

/// How something is, as a small dot.
pub fn dot(color: Hsla) -> Div {
    div().flex_none().size(px(6.)).rounded_full().bg(color)
}

/// How something is, in a word on a tint of `color`: paused, merged.
pub fn chip(text: impl Into<SharedString>, color: Hsla, cx: &App) -> Div {
    div()
        .flex_none()
        .px(px(6.))
        .rounded(cx.theme().radius)
        .bg(color.opacity(TINT))
        .text_size(SMALL)
        .line_height(px(18.))
        .text_color(color)
        .child(text.into())
}

/// The room for a logo or an icon at the start of a row.
pub fn tile(cx: &App) -> Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(28.))
        .rounded(cx.theme().radius)
}

/// An icon beside quiet text.
pub fn icon(icon: impl Into<Icon>, cx: &App) -> Icon {
    icon.into().xsmall().text_color(cx.theme().muted_foreground)
}

/// A quiet line with an icon, for things worth knowing.
pub fn notice(icon: Icon, color: Hsla, text: impl Into<SharedString>, cx: &App) -> Div {
    h_flex()
        .w_full()
        .gap_2()
        .items_start()
        .text_size(SMALL)
        .line_height(px(17.))
        .text_color(cx.theme().muted_foreground)
        .child(
            div()
                .flex_none()
                .mt(px(2.))
                .child(icon.xsmall().text_color(color)),
        )
        .children(
            Some(text.into())
                .filter(|text: &SharedString| !text.is_empty())
                .map(|text| div().flex_1().min_w_0().child(text)),
        )
}

/// Something that went wrong, until it is closed.
pub fn problem(
    id: &'static str,
    text: SharedString,
    close: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    h_flex()
        .id(id)
        .role(Role::Alert)
        .aria_label(text.clone())
        .w_full()
        .pl(px(12.))
        .pr(px(6.))
        .py(px(6.))
        .gap_2()
        .items_start()
        .rounded(theme.radius_lg)
        .border_1()
        .border_color(theme.danger.opacity(0.45))
        .bg(theme.danger.opacity(0.06))
        .text_sm()
        .child(
            div().flex_none().mt(px(5.)).child(
                Icon::new(IconName::CircleX)
                    .xsmall()
                    .text_color(theme.danger),
            ),
        )
        .child(div().flex_1().min_w_0().py(px(2.)).child(text))
        .child(
            Button::new("close")
                .ghost()
                .small()
                .icon(icon(IconName::Close, cx))
                .accessibility_label("Dismiss")
                .on_click(close),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    #[test]
    fn a_command_wraps_only_at_its_spaces() {
        let drawn = super::unbroken("ls --all a-b && rm -rf / home/x|y\n- é");
        let shown = drawn.replace('\u{2060}', "·");
        assert_eq!(shown, "ls --·all a-·b && rm -·rf / home/·x|·y\n- é");
        // Nothing an agent writes passes for one of these.
        assert!(!runner_core::tools::visible(&drawn).contains('\u{2060}'));
    }

    fn luminance(color: &str) -> f64 {
        let channel = |at: usize| {
            let c = f64::from(u8::from_str_radix(&color[at..at + 2], 16).unwrap()) / 255.;
            match c <= 0.04045 {
                true => c / 12.92,
                false => ((c + 0.055) / 1.055).powf(2.4),
            }
        };
        0.2126 * channel(1) + 0.7152 * channel(3) + 0.0722 * channel(5)
    }

    fn contrast(one: &str, other: &str) -> f64 {
        let (one, other) = (luminance(one) + 0.05, luminance(other) + 0.05);
        one.max(other) / one.min(other)
    }

    /// Text has to be readable on everything it is drawn on.
    #[test]
    fn text_stands_out_from_what_is_behind_it() {
        let set: Value = serde_json::from_str(include_str!("theme.json")).unwrap();
        for look in set["themes"].as_array().unwrap() {
            let color = |name: &str| look["colors"][name].as_str().unwrap();
            let code = |name: &str| look["highlight"][name].as_str().unwrap();
            let check = |text: &str, color: &str, back: &str, background: &str, least: f64| {
                let contrast = contrast(color, background);
                let look = &look["name"];
                assert!(contrast >= least, "{look}: {text} on {back}: {contrast:.2}");
            };
            let behind = [
                "background",
                "sidebar.background",
                "sidebar.accent.background",
                "group_box.background",
                "secondary.background",
                "popover.background",
                "list.hover.background",
                "muted.background",
                "accent.background",
            ];
            let texts = [
                "foreground",
                "muted.foreground",
                "warning.background",
                "danger.background",
                "success.background",
                "sidebar.foreground",
            ];
            for text in texts {
                for back in behind {
                    check(text, color(text), back, color(back), 4.5);
                }
            }
            for (_, style) in look["highlight"]["syntax"].as_object().unwrap() {
                let Some(text) = style["color"].as_str() else {
                    continue;
                };
                for back in [
                    "editor.background",
                    "created.background",
                    "deleted.background",
                ] {
                    check(text, text, back, code(back), 4.5);
                }
            }
            check(
                "a button",
                color("primary.foreground"),
                "it",
                color("primary.background"),
                4.5,
            );
            check(
                "the chip of subagents at work",
                color("base.blue"),
                "its tint",
                color("base.blue.light"),
                4.5,
            );
            check(
                "a focus ring",
                color("ring"),
                "the window",
                color("background"),
                3.,
            );
        }
    }
}
