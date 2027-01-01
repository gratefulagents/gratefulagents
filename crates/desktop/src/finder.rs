//! Finding a run by typing, or going somewhere without the mouse.

use gpui_kit::assets::IconName as Extra;
use gpui_kit::component::command::{Command, CommandGroup, CommandItem, CommandState};
use gpui_kit::component::kbd::Kbd;
use gpui_kit::component::{ActiveTheme as _, Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::app::{NewRun, folder_name};
use crate::runs::{Listed, RunId};
use crate::settings;
use crate::sidebar::{ago, mark, now, status_words};
use crate::theme;

/// How many runs are listed at once.
const MOST: usize = 40;

/// Where the user wants to go, or none if nowhere.
pub struct Chosen(pub Option<Goal>);

#[derive(Clone, Debug, PartialEq)]
pub enum Goal {
    New,
    Claude,
    Plugins,
    Cloud,
    Run(RunId),
}

pub struct Finder {
    runs: Vec<Listed>,
    list: Entity<CommandState>,
}

impl EventEmitter<Chosen> for Finder {}

impl Finder {
    pub fn new(runs: Vec<Listed>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let list = cx.new(|cx| CommandState::new(window, cx));
        list.update(cx, |list, cx| list.focus(window, cx));
        Self { runs, list }
    }
}

/// Whether every word of `query` is in `text`.
fn matches(query: &str, text: &str) -> bool {
    let text = text.to_lowercase();
    query.split_whitespace().all(|word| text.contains(word))
}

/// The runs and the places that `query` finds.
fn found<'a>(runs: &'a [Listed], query: &str) -> (Vec<&'a Listed>, Vec<(Goal, &'static str)>) {
    let query = query.to_lowercase();
    let runs = runs.iter().filter(|run| {
        let how = status_words(run).unwrap_or_default();
        matches(&query, &format!("{} {} {how}", run.title, run.source))
    });
    let places = [
        (Goal::New, "New run"),
        (Goal::Claude, crate::import::LABEL),
        (Goal::Plugins, "Plugins"),
        (Goal::Cloud, "Cloud"),
    ];
    let places = places.into_iter().filter(|(_, name)| matches(&query, name));
    (runs.collect(), places.collect())
}

/// What stands in a row after the lane of the marks.
fn line(mark: Option<AnyElement>) -> Div {
    let lane = h_flex().flex_none().w(px(14.)).justify_center();
    h_flex().w_full().gap_2().child(lane.children(mark))
}

impl Render for Finder {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let query = self.list.read(cx).query(cx);
        let (mut runs, places) = found(&self.runs, &query);
        let more = runs.len() > MOST;
        runs.truncate(MOST);
        let now = now();
        let mut groups = Vec::new();
        let mut goals = Vec::new();
        if !runs.is_empty() {
            let runs: Vec<Listed> = runs.into_iter().cloned().collect();
            goals.push(runs.iter().map(|run| Goal::Run(run.id.clone())).collect());
            groups.push(
                CommandGroup::new()
                    .label("Runs")
                    .items(runs.into_iter().map(|run| {
                        let name = match status_words(&run) {
                            Some(how) => format!("{}, {how}, {}", run.title, run.source),
                            None => format!("{}, {}", run.title, run.source),
                        };
                        CommandItem::new().label(name).child(move |_, cx| {
                            let place = match &run.folder {
                                Some(folder) => folder_name(folder),
                                None => run.source.clone(),
                            };
                            line(mark(&run, cx))
                                .child(div().flex_1().min_w_0().truncate().child(run.title.clone()))
                                .child(
                                    theme::note(cx)
                                        .flex_none()
                                        .w(px(140.))
                                        .truncate()
                                        .child(place),
                                )
                                .child(
                                    theme::note(cx)
                                        .flex_none()
                                        .w(px(28.))
                                        .text_right()
                                        .whitespace_nowrap()
                                        .child(ago(run.updated_at, now)),
                                )
                        })
                    })),
            );
        }
        if !places.is_empty() {
            goals.push(
                places
                    .iter()
                    .map(|(goal, _)| goal.clone())
                    .collect::<Vec<_>>(),
            );
            groups.push(
                CommandGroup::new()
                    .label("Go to")
                    .items(places.into_iter().map(|(goal, name)| {
                        let hint = (goal == Goal::New)
                            .then(|| Kbd::binding_for_action(&NewRun, None, window))
                            .flatten()
                            .map(|hint| hint.appearance(false));
                        CommandItem::new().label(name).child(move |_, cx| {
                            let icon = match goal {
                                Goal::Claude => Icon::new(Extra::FileInput),
                                Goal::Plugins => Icon::new(Extra::Plug),
                                Goal::Cloud => settings::cloud_icon(),
                                _ => Icon::new(Extra::SquarePen),
                            };
                            let icon = icon.size(px(14.)).text_color(cx.theme().muted_foreground);
                            line(Some(icon.into_any_element()))
                                .child(div().flex_1().child(name))
                                .children(hint.clone())
                        })
                    })),
            );
        }
        let this = cx.entity().downgrade();
        let (chosen, left) = (this.clone(), this.clone());
        // All of it is in view in the smallest window too.
        let high = window.viewport_size().height;
        let over = (high * 0.12).clamp(px(40.), px(96.));
        let rest = px(if more { 100. } else { 68. });
        let command = groups.into_iter().fold(
            Command::new(&self.list)
                .filterable(false)
                .placeholder("Find a run by its name, folder or state")
                .aria_label("Find a run")
                .max_h((high - over - rest).min(px(380.)))
                .empty(|_, _, cx| theme::note(cx).py_6().text_center().child("No run matches"))
                .on_query(move |_, _, cx| {
                    this.update(cx, |_, cx| cx.notify()).ok();
                })
                .on_confirm(move |at, _, cx| {
                    let goals: &Vec<Goal> = &goals[at.section];
                    let goal = goals[at.row].clone();
                    chosen.update(cx, |_, cx| cx.emit(Chosen(Some(goal)))).ok();
                })
                .on_cancel(move |_, cx| {
                    left.update(cx, |_, cx| cx.emit(Chosen(None))).ok();
                })
                .when(more, |this| {
                    this.footer(|_, _, cx| {
                        theme::note(cx)
                            .pl_3()
                            .pr_2()
                            .py(px(6.))
                            .border_t_1()
                            .border_color(cx.theme().border)
                            .child(format!(
                                "The last {MOST} are listed. Type more to find others."
                            ))
                    })
                }),
            Command::group,
        );
        div()
            .id("finder")
            .absolute()
            .inset_0()
            .flex()
            .justify_center()
            .items_start()
            .pt(over)
            .bg(theme.overlay)
            .occlude()
            .on_click(cx.listener(|_, _, _, cx| cx.emit(Chosen(None))))
            .child(
                v_flex()
                    .id("finder-box")
                    .w(px(600.))
                    .max_w(relative(0.9))
                    .rounded(theme.radius_lg)
                    .border_1()
                    .border_color(theme.input)
                    .bg(theme.popover)
                    .shadow_xl()
                    .overflow_hidden()
                    // A click in the box is not one beside it.
                    .on_click(|_, _, cx| cx.stop_propagation())
                    // GPUI does not cut it out of the corners of the box.
                    .child(command.bordered(false).rounded(theme.radius_lg - px(1.))),
            )
    }
}

#[cfg(test)]
mod tests {
    use service::Status;

    use super::{Goal, found};
    use crate::runs::{Listed, Place, RunId};

    #[test]
    fn a_run_is_found_by_any_of_its_words() {
        let run = |title: &str, source: &str, status| Listed {
            id: RunId {
                place: Place::Here,
                id: title.into(),
            },
            title: title.into(),
            source: source.into(),
            plain: false,
            folder: None,
            repository: None,
            coordinator: false,
            project: None,
            delegated: false,
            workspace: None,
            worktree: None,
            model: String::new(),
            effort: None,
            status,
            asks: status == Status::Asking,
            problem: None,
            commands: Vec::new(),
            subagent_names: Default::default(),
            unread: false,
            updated_at: 0,
        };
        let runs = [
            run("Fix the leap year test", "~/code/almanac", Status::Done),
            run("Publish the release", "~/code/site", Status::Asking),
        ];
        let titles = |query: &str| -> Vec<String> {
            let (runs, _) = found(&runs, query);
            runs.into_iter().map(|run| run.title.clone()).collect()
        };
        assert_eq!(titles("").len(), 2);
        assert_eq!(titles("almanac LEAP"), ["Fix the leap year test"]);
        assert_eq!(titles("needs"), ["Publish the release"]);
        assert!(titles("leap site").is_empty());
        assert_eq!(found(&runs, "plug").1, [(Goal::Plugins, "Plugins")]);
    }
}
