//! The list of models a button opens. The newest of each kind stand under the
//! plan that pays for them, the older ones a row away, and typing finds any.

use std::cmp::Reverse;
use std::ops::Range;
use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::command::{Command, CommandGroup, CommandItem, CommandState};
use gpui_kit::component::popover::Popover;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, IndexPath, Sizable as _, StyledExt as _,
    h_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use runner_core::model::ModelChoice;
use runner_core::{ByProvider, Provider, copilot};

use crate::accounts::mark;
use crate::fuzzy;
use crate::manage::Models;
use crate::picker::MOST;
use crate::runs::Place;
use crate::theme;
use crate::usage::Used;

/// Wide enough for what most models are for.
const WIDE: Pixels = px(480.);
/// How wide their names are, so what each is for starts at the same place.
const NAMES: Pixels = px(148.);
/// The room before each row, for a mark or a check.
const MARK: Pixels = px(14.);
/// How high a row is, and the line between two plans, as the kit draws them.
const ROW: Pixels = px(32.);
const LINE: Pixels = px(9.);

/// One such list, as the user left it.
pub struct ModelList {
    list: Entity<CommandState>,
    /// Where the models are for, while it is open.
    open: Option<Place>,
    /// Whose older models are listed too.
    older: ByProvider<bool>,
}

/// What it offers now, and for what.
pub struct Offer {
    pub button: Button,
    pub anchor: Anchor,
    pub place: Place,
    pub available: ByProvider<bool>,
    /// The model in use.
    pub now: String,
    /// Leave out the one in use if no account has it.
    pub only_listed: bool,
    /// What one is chosen for.
    pub about: Option<&'static str>,
    /// How much of each plan is used, if that is known.
    pub used: ByProvider<Option<Used>>,
    /// How to add a plan that is not available.
    pub sign_in: Option<SignIn>,
}

pub type SignIn = Rc<dyn Fn(Provider, &mut Window, &mut App)>;

enum Row {
    /// Which plan the ones after it are of.
    Plan(Provider),
    Model {
        id: String,
        name: SharedString,
        /// The letters of the name that were typed.
        letters: Vec<Range<usize>>,
        about: SharedString,
    },
    /// Lists the older ones of a plan, of which there are `many`, or hides
    /// them if they are `open`.
    Older {
        plan: Provider,
        many: usize,
        open: bool,
    },
    SignIn(Provider),
}

impl ModelList {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self {
            list: cx.new(|cx| CommandState::new(window, cx)),
            open: None,
            older: ByProvider::default(),
        }
    }

    /// Where the models are for, if the user is choosing one now.
    pub fn place(&self) -> Option<Place> {
        self.open
    }

    fn turn(&mut self, open: Option<Place>, window: &mut Window, cx: &mut Context<Self>) {
        if open.is_some() && self.open.is_none() {
            // The last one may be scrolled, or have something typed in it.
            self.list = cx.new(|cx| CommandState::new(window, cx));
            self.list.update(cx, |list, cx| list.focus(window, cx));
            self.older = ByProvider::default();
        }
        self.open = open;
        cx.notify();
    }

    /// List the `many` older models of `plan` under their row, which is at
    /// `row`, or no longer.
    fn turn_older(
        &mut self,
        plan: Provider,
        many: usize,
        row: IndexPath,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.older[plan] ^= true;
        // A click on the row took the keys from the field.
        self.list.update(cx, |list, cx| list.focus(window, cx));
        if self.older[plan] {
            // The last one comes into view with those before it, and then
            // their row, so that at the end of the list they are seen too.
            let last = IndexPath::new(row.row + many).section(row.section);
            go_to(&self.list, Some(last), 2, window);
            go_to(&self.list, Some(row), 3, window);
        }
        cx.notify();
    }

    /// The button of `offer`, with the list it opens. `choose` is told which
    /// model the user wants. The owner draws again whenever this changes.
    pub fn render(
        this: &Entity<Self>,
        offer: Offer,
        models: &Entity<Models>,
        choose: impl Fn(String, &mut Window, &mut App) + 'static,
        cx: &App,
    ) -> Popover {
        let Self { list, open, older } = this.read(cx);
        let Offer {
            button,
            anchor,
            place,
            available,
            now,
            only_listed,
            about,
            used,
            sign_in,
        } = offer;
        let (mut groups, mut many) = (Vec::new(), 0);
        // Nobody sees it while it is closed.
        if open.is_some() {
            let listed = models.read(cx).at(place);
            let choices = match only_listed {
                true => listed.offered(&available).cloned().collect(),
                false => listed.choices(&available, &now),
            };
            let query = list.read(cx).query(cx);
            many = choices.len();
            groups = rows(&query, &choices, &now, older);
            if sign_in.is_some() && query.trim().is_empty() {
                let missing = Provider::ALL.into_iter().filter(|&plan| !available[plan]);
                groups.push(missing.map(Row::SignIn).collect());
            }
        }
        let at = groups.iter().enumerate().find_map(|(section, rows)| {
            let in_use = |row: &Row| matches!(row, Row::Model { id, .. } if *id == now);
            let row = rows.iter().position(in_use)?;
            Some(IndexPath::new(row).section(section))
        });
        let (groups, choose) = (Rc::new(groups), Rc::new(choose));
        let (list, models, opened) = (list.clone(), models.clone(), this.downgrade());
        let (this, signed_in) = (opened.clone(), available.any());
        theme::over(Popover::new("models"), cx)
            .anchor(anchor)
            .trigger(button)
            .open(open.is_some())
            .track_focus(&list.focus_handle(cx))
            .w(WIDE)
            .max_w(WIDE)
            .on_open_change(move |open, window, cx| {
                let open = open.then_some(place);
                opened
                    .update(cx, |this, cx| this.turn(open, window, cx))
                    .ok();
            })
            .content(move |_, window, cx| {
                // It keeps the height it opens with. Over its button, the
                // field would otherwise move with each letter typed in it.
                let tall = window.use_keyed_state(("tall", many), cx, |_, _| None);
                let high = window.viewport_size().height;
                // Over its button it has most of the window, and under it
                // what is left from a little over the middle.
                let taken = match anchor {
                    Anchor::BottomLeft | Anchor::BottomRight => px(60.),
                    _ => px(135.),
                };
                let mut most = (high * 0.6 - taken).clamp(px(150.), px(420.));
                if tall.read(cx).is_none() {
                    // Start at the one in use, so Return changes nothing.
                    go_to(&list, at, 1, window);
                    most = cut(groups.iter().map(Vec::len), most);
                }
                let (typed, confirmed, closed) = (this.clone(), this.clone(), this.clone());
                let (goals, choose, sign_in) = (groups.clone(), choose.clone(), sign_in.clone());
                let models = models.clone();
                let command = Command::new(&list)
                    .bordered(false)
                    .rounded(theme::filling(cx))
                    .filterable(false)
                    .placeholder("Find a model")
                    .max_h(most)
                    .empty(move |_, _, cx| {
                        theme::note(cx).py_6().text_center().child(match many {
                            0 => "No models listed yet",
                            _ => "No model matches",
                        })
                    })
                    .on_query(move |_, _, cx| drop(typed.update(cx, |_, cx| cx.notify())))
                    .on_confirm(move |at, window, cx| {
                        let Some(row) = goals.get(at.section).and_then(|rows| rows.get(at.row))
                        else {
                            return;
                        };
                        confirmed
                            .update(cx, |this, cx| match *row {
                                Row::Older { plan, many, .. } => {
                                    this.turn_older(plan, many, at, window, cx)
                                }
                                _ => this.turn(None, window, cx),
                            })
                            .ok();
                        match (row, &sign_in) {
                            (Row::Model { id, .. }, _) => choose(id.clone(), window, cx),
                            (Row::SignIn(plan), Some(sign_in)) => sign_in(*plan, window, cx),
                            _ => {}
                        }
                    })
                    .on_cancel(move |window, cx| {
                        closed
                            .update(cx, |this, cx| this.turn(None, window, cx))
                            .ok();
                    })
                    .footer(move |_, _, cx| foot(&models, place, signed_in, about, cx))
                    .when_some(*tall.read(cx), |this, tall: Pixels| this.h(tall));
                let command = groups.iter().fold(command, |command, rows| {
                    let rows = rows.iter().map(|row| item(row, &now, &used));
                    command.separator().group(CommandGroup::new().items(rows))
                });
                div()
                    .on_children_prepainted(move |drawn, _, cx| {
                        if let Some(drawn) = drawn.first() {
                            theme::set(&tall, Some(drawn.size.height), cx);
                        }
                    })
                    .child(command)
            })
    }
}

/// How high a list of plans with this many `rows` is, if it may be `most`. One
/// that goes on ends halfway through a row. At the end of a plan it would look
/// as if there were no other.
fn cut(rows: impl IntoIterator<Item = usize>, most: Pixels) -> Pixels {
    let (mut end, mut cut) = (px(0.), most);
    for rows in rows.into_iter().filter(|&rows| rows > 0) {
        for _ in 0..rows {
            if end + ROW * 0.5 <= most {
                cut = end + ROW * 0.5;
            }
            end += ROW;
        }
        end += LINE;
    }
    if end - LINE <= most { most } else { cut }
}

/// Go to the row at `at` once `frames` more are drawn: the list only knows of
/// rows it has drawn.
fn go_to(list: &Entity<CommandState>, at: Option<IndexPath>, frames: u8, window: &mut Window) {
    let list = list.clone();
    window.on_next_frame(move |window, cx| match frames {
        0 | 1 => list.update(cx, |list, cx| list.set_selected_index(at, window, cx)),
        _ => go_to(&list, at, frames - 1, window),
    });
}

/// What `id` is a version of, and which: `gpt-6.2-sol` is 6.2 of `gpt-sol`.
fn version(id: &str) -> (String, Vec<u32>) {
    let number = |part: &&str| part.split('.').all(|it| it.parse::<u32>().is_ok());
    let name: Vec<&str> = id.split('-').filter(|part| !number(part)).collect();
    // Any others are the day it came out, and so is one of eight digits.
    let numbers = id.split('-').skip_while(|part| !number(part));
    let numbers = numbers.take_while(number).filter(|part| part.len() < 8);
    let numbers = numbers.flat_map(|part| part.split('.'));
    let version = numbers.filter_map(|it| it.parse().ok()).collect();
    (name.join("-"), version)
}

/// Those of `choices` that another one replaces, but for the one in use, `now`.
fn older<'a>(choices: &[&'a ModelChoice], now: &str) -> Vec<&'a ModelChoice> {
    let versions: Vec<_> = choices.iter().map(|it| version(&it.id)).collect();
    let old = choices
        .iter()
        .zip(&versions)
        .filter(|(choice, (name, of))| {
            let newer = |(other, newer): &(String, Vec<u32>)| other == name && newer > of;
            choice.id != now && versions.iter().any(newer)
        });
    old.map(|(choice, _)| *choice).collect()
}

/// What is listed of `choices` for `query`: a group for each plan. With
/// nothing typed, the older ones are behind a row of their own unless they
/// are `opened`.
fn rows(
    query: &str,
    choices: &[ModelChoice],
    now: &str,
    opened: &ByProvider<bool>,
) -> Vec<Vec<Row>> {
    let row = |choice: &ModelChoice, mut letters: Vec<Range<usize>>| {
        // They stand under the plan that says so.
        let name = choice.name.trim_end_matches(" (Copilot)");
        letters.retain(|typed| typed.end <= name.len());
        Row::Model {
            id: choice.id.clone(),
            name: name.to_owned().into(),
            letters,
            // The others all say the same, which is what the plan is called.
            about: match Provider::for_model(&choice.id) {
                Provider::ChatGpt => choice.about.clone().into(),
                Provider::Claude | Provider::Copilot => SharedString::default(),
            },
        }
    };
    // An id may be typed too, which has these where a name has spaces.
    let query = query.trim().trim_start_matches(copilot::PREFIX);
    let query = query.replace('-', " ");
    let mut plans = Vec::new();
    for plan in Provider::ALL {
        let its = |choice: &&ModelChoice| Provider::for_model(&choice.id) == plan;
        let choices: Vec<&ModelChoice> = choices.iter().filter(its).collect();
        let (mut rows, mut score) = (vec![Row::Plan(plan)], 0);
        if query.is_empty() {
            let mut old = older(&choices, now);
            let (many, open) = (old.len(), opened[plan]);
            // A row for a single one would take as much room as the one.
            if many == 1 {
                old.clear();
            }
            let listed = choices.iter().filter(|it| !old.contains(it));
            rows.extend(listed.map(|it| row(it, Vec::new())));
            if !old.is_empty() {
                rows.push(Row::Older { plan, many, open });
            }
            if open {
                rows.extend(old.into_iter().map(|it| row(it, Vec::new())));
            }
        } else {
            let hits = fuzzy::search(&query, choices.iter().map(|it| &*it.name), MOST);
            score = hits.first().map_or(0, |hit| hit.score);
            let hits = hits.into_iter();
            rows.extend(hits.map(|hit| row(choices[hit.at], hit.letters)));
        }
        if rows.len() > 1 {
            plans.push((score, rows));
        }
    }
    // What fits best comes first.
    plans.sort_by_key(|(score, _)| Reverse(*score));
    plans.into_iter().map(|(_, rows)| rows).collect()
}

fn item(row: &Row, now: &str, used: &ByProvider<Option<Used>>) -> CommandItem {
    // What each has starts at the same place, after its icon if it has one.
    let line = |icon: Option<Icon>| {
        let icon = icon.map(|icon| icon.size(MARK));
        let room = div().flex_none().size(MARK).children(icon);
        h_flex().w_full().gap_2().child(room)
    };
    match row {
        Row::Plan(plan) => {
            let (plan, used) = (*plan, used[*plan].clone());
            let said = match &used {
                Some(used) => format!("{}. {}", plan.name(), used.said),
                None => plan.name().into(),
            };
            // It cannot be chosen, and is there for those after it.
            let item = CommandItem::new().label(said).disabled(true);
            item.child(move |_, cx| {
                let used = used.as_ref().map(|used| {
                    h_flex()
                        .flex_none()
                        .gap_2()
                        .child(theme::note(cx).child(used.said.clone()))
                        .child(div().w(px(48.)).child(used.bar(cx)))
                });
                line(Some(mark(plan)))
                    .text_color(cx.theme().foreground)
                    .child(div().flex_1().font_medium().child(plan.name()))
                    .children(used)
            })
        }
        Row::Model {
            id,
            name,
            letters,
            about,
        } => {
            let in_use = id == now;
            let mut said = name.to_string();
            if in_use {
                said.push_str(", in use");
            }
            if !about.is_empty() {
                said.push_str(&format!(". {about}"));
            }
            let (name, letters, about) = (name.clone(), letters.clone(), about.clone());
            CommandItem::new().label(said).child(move |_, cx| {
                let typed = HighlightStyle {
                    color: Some(cx.theme().foreground),
                    font_weight: Some(FontWeight::BOLD),
                    ..Default::default()
                };
                let marked = letters.iter().cloned().map(|letters| (letters, typed));
                let name = StyledText::new(name.clone()).with_highlights(marked);
                let name = div().min_w_0().truncate().child(name);
                let icon = in_use.then(|| Icon::new(IconName::Check));
                line(icon)
                    .child(match about.is_empty() {
                        true => name.flex_1(),
                        false => name.flex_none().w(NAMES),
                    })
                    .when(!about.is_empty(), |this| {
                        let about = theme::note(cx).child(about.clone());
                        this.child(about.flex_1().min_w_0().truncate())
                    })
            })
        }
        Row::Older { plan, many, open } => {
            let words: SharedString = match open {
                true => "Hide older models".into(),
                false => format!("Show {many} older models").into(),
            };
            let said = format!("{words}: {}", plan.name());
            CommandItem::new().label(said).child(move |_, cx| {
                line(None)
                    .text_color(cx.theme().muted_foreground)
                    .child(words.clone())
            })
        }
        Row::SignIn(plan) => {
            let (plan, words) = (*plan, format!("Sign in to {}…", plan.name()));
            let words = SharedString::from(words);
            CommandItem::new().label(words.clone()).child(move |_, cx| {
                line(Some(mark(plan)))
                    .text_color(cx.theme().muted_foreground)
                    .child(words.clone())
            })
        }
    }
}

/// Under the list: what one is chosen for or what went wrong, and a way to
/// look for new ones.
fn foot(
    models: &Entity<Models>,
    place: Place,
    signed_in: bool,
    about: Option<&'static str>,
    cx: &App,
) -> Div {
    let listed = models.read(cx).at(place);
    let (reading, problem) = (listed.is_reading(), listed.problem());
    let label = match &problem {
        _ if reading => "Checking…",
        Some(_) => "Try again",
        None => "Refresh",
    };
    let words = match signed_in {
        true => problem.or(about.map(Into::into)),
        false => Some("Sign in to list models.".into()),
    };
    let models = models.clone();
    let again = Button::new("refresh-models")
        .ghost()
        .xsmall()
        .text_color(cx.theme().muted_foreground)
        .label(label)
        .tooltip("Look for new models")
        .disabled(reading)
        .on_click(move |_, _, cx| models.update(cx, |models, cx| models.reload(true, cx)));
    h_flex()
        .w_full()
        .gap_2()
        .pl_3()
        .pr_2()
        .py(px(6.))
        .border_t_1()
        .border_color(cx.theme().border)
        .child(
            theme::note(cx)
                .flex_1()
                .min_w_0()
                .whitespace_normal()
                .children(words),
        )
        .when(signed_in, |this| this.child(again))
}

#[cfg(test)]
mod tests {
    use super::{Row, cut, rows, version};
    use gpui_kit::px;
    use runner_core::model::ModelChoice;
    use runner_core::{ByProvider, copilot};

    /// The rows as they are read, with the model in use marked.
    fn listed(query: &str, ids: &[&str], now: &str, opened: (bool, bool)) -> Vec<String> {
        let choices = ids.iter().map(|id| ModelChoice {
            id: (*id).into(),
            name: match id.strip_prefix(copilot::PREFIX) {
                Some(id) => format!("{} (Copilot)", id.replace('-', " ")),
                None => id.replace('-', " "),
            },
            ..ModelChoice::default()
        });
        let opened = ByProvider {
            chatgpt: opened.0,
            claude: opened.1,
            copilot: false,
        };
        let groups = rows(query, &choices.collect::<Vec<_>>(), now, &opened);
        let words = groups.into_iter().flatten().map(|row| match row {
            Row::Plan(plan) => format!("[{}]", plan.name()),
            Row::Model { id, .. } if id == now => format!("*{id}"),
            Row::Model { id, .. } => id,
            Row::Older { many, open, .. } => format!("{many} older, {open}"),
            Row::SignIn(plan) => format!("sign in to {}", plan.name()),
        });
        words.collect()
    }

    const ALL: [&str; 10] = [
        "gpt-6.3-astra",
        "gpt-6.2-astra",
        "gpt-6.2-sol",
        "gpt-6-luna",
        "gpt-5.6-luna",
        "claude-opus-5-6",
        "claude-sonnet-5-6",
        "claude-opus-5",
        "claude-opus-4-5-20251101",
        "claude-sonnet-4-6",
    ];

    #[test]
    fn a_list_that_goes_on_ends_halfway_through_a_row() {
        // One plan, and a second whose name would be just out of sight.
        assert_eq!(cut([6, 6, 5], px(408.)), px(377.));
        assert_eq!(cut([6, 6, 5], px(420.)), px(418.));
        assert_eq!(cut([3, 0, 2], px(408.)), px(408.));
    }

    #[test]
    fn a_model_is_a_version_of_its_kind() {
        let of = |id| {
            let (name, version) = version(id);
            let version: Vec<_> = version.iter().map(u32::to_string).collect();
            format!("{name} {}", version.join("."))
        };
        assert_eq!(of("gpt-6.3-astra"), "gpt-astra 6.3");
        assert_eq!(of("gpt-6-astra"), "gpt-astra 6");
        assert_eq!(of("claude-opus-5-6"), "claude-opus 5.6");
        // The day it came out is no version.
        assert_eq!(of("claude-opus-4-5-20251101"), "claude-opus 4.5");
        assert_eq!(of("gpt-6.3-astra-2026-01-05"), "gpt-astra 6.3");
        assert_eq!(of("gpt-4o"), "gpt-4o ");
        assert_eq!(of("copilot/gpt-5.3-codex"), "copilot/gpt-codex 5.3");
    }

    #[test]
    fn older_models_are_a_row_away_but_for_the_one_in_use() {
        let closed = (false, false);
        assert_eq!(
            listed("", &ALL, "gpt-6.3-astra", closed),
            [
                "[ChatGPT]",
                "*gpt-6.3-astra",
                "gpt-6.2-sol",
                "gpt-6-luna",
                "2 older, false",
                "[Claude Code]",
                "claude-opus-5-6",
                "claude-sonnet-5-6",
                "3 older, false",
            ]
        );
        // The other one that is left is no more than its row would be.
        assert_eq!(
            listed("", &ALL[..5], "gpt-6.2-astra", closed),
            [
                "[ChatGPT]",
                "gpt-6.3-astra",
                "*gpt-6.2-astra",
                "gpt-6.2-sol",
                "gpt-6-luna",
                "gpt-5.6-luna",
            ]
        );
        let opened = listed("", &ALL[5..], "claude-opus-5", (false, true));
        assert_eq!(
            opened,
            [
                "[Claude Code]",
                "claude-opus-5-6",
                "claude-sonnet-5-6",
                "*claude-opus-5",
                "2 older, true",
                "claude-opus-4-5-20251101",
                "claude-sonnet-4-6",
            ]
        );
    }

    #[test]
    fn typing_finds_every_model_the_best_first() {
        let find = |query| listed(query, &ALL, "gpt-6.3-astra", (false, false));
        assert_eq!(
            find("opus"),
            [
                "[Claude Code]",
                "claude-opus-5-6",
                "claude-opus-5",
                "claude-opus-4-5-20251101",
            ]
        );
        // As an id, and of whichever plan has it.
        assert_eq!(find("gpt-5.6"), ["[ChatGPT]", "gpt-5.6-luna"]);
        assert_eq!(find(" 6.2 sol "), ["[ChatGPT]", "gpt-6.2-sol"]);
        assert_eq!(find("kite"), Vec::<String>::new());
    }

    #[test]
    fn copilots_models_are_its_own_even_if_another_plan_has_them() {
        let ids = [
            "gpt-6.2-sol",
            "claude-opus-5-6",
            "copilot/claude-opus-5.6",
            "copilot/gpt-6.2-sol",
            "copilot/gpt-6-sol",
            "copilot/gpt-5-sol",
        ];
        let find = |query| listed(query, &ids, "copilot/gpt-6.2-sol", (false, false));
        assert_eq!(
            find("")[4..],
            [
                "[GitHub Copilot]",
                "copilot/claude-opus-5.6",
                "*copilot/gpt-6.2-sol",
                "2 older, false",
            ]
        );
        // By its name, which it is listed without, and as an id.
        assert_eq!(find("copilot").len(), 5);
        assert_eq!(
            find("copilot/gpt-5-sol").last().unwrap(),
            "copilot/gpt-5-sol"
        );
        let choice = ModelChoice {
            id: ids[3].into(),
            name: "Sol (Copilot)".into(),
            ..ModelChoice::default()
        };
        let found = rows("s copilot", &[choice], "", &ByProvider::default());
        let Row::Model { name, letters, .. } = &found[0][1] else {
            panic!("not listed");
        };
        assert_eq!((&**name, letters.len()), ("Sol", 1));
    }
}
