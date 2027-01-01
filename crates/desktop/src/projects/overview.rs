//! Where a project stands. What waits for the user comes first, then what
//! they can review, and then what goes on by itself.

use std::collections::HashSet;

use api::automation::Target;
use gpui_kit::assets::IconName as Extra;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Textarea;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, StyledExt as _, h_flex,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use service::Status;

use super::{Open, Page, called, location};
use crate::app::App as Main;
use crate::runs::{Listed, RunId};
use crate::{settings, sidebar, theme, tool};

/// How many finished runs are listed at first.
const FEW: usize = 6;
/// How many of the latest runs are compared with Git.
const CHECKED: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Group {
    NeedsYou,
    Working,
    Review,
    Failed,
    Finished,
}

impl Group {
    fn of(status: Status, asks: bool, commands: bool, changes: bool) -> Self {
        match status {
            _ if asks => Self::NeedsYou,
            Status::Asking => Self::NeedsYou,
            Status::Running => Self::Working,
            Status::Failed | Status::Interrupted | Status::Limit => Self::Failed,
            Status::Done if commands => Self::Working,
            Status::Done if changes => Self::Review,
            Status::Done | Status::Stopped | Status::Moved => Self::Finished,
        }
    }
}

/// What a run changed: how many files, and the lines added and removed.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Changes {
    files: usize,
    added: usize,
    removed: usize,
}

type Row<'a> = (&'a Listed, Option<Changes>);

fn since(run: &Listed) -> String {
    match sidebar::ago(run.updated_at, sidebar::now()) {
        ago if ago == "now" => "just now".into(),
        ago => format!("{ago} ago"),
    }
}

/// The start of a sentence.
fn capital(words: &str) -> String {
    let mut words = words.to_owned();
    words[..1].make_ascii_uppercase();
    words
}

impl Page {
    /// The project's conversation, also one started since the page was opened.
    fn coordinator(&self, app: &Main) -> Option<RunId> {
        let known = self.project.as_ref().and_then(|p| p.coordinator.clone());
        let id = known.or_else(|| {
            let lead = |run: &&Listed| run.coordinator && self.contains(run);
            Some(app.list.iter().find(lead)?.id.id.clone())
        })?;
        Some(RunId {
            place: self.store.place,
            id,
        })
    }

    /// The finished runs whose diff is their own. Of those that share the
    /// folder it is only the latest, as an older one would count later edits.
    fn reviewable<'a>(&self, app: &'a Main) -> Vec<&'a Listed> {
        let mut shared = HashSet::new();
        app.list
            .iter()
            .filter(|run| {
                self.contains(run)
                    && !run.coordinator
                    // It has no copy or folder of the user's to compare.
                    && !run.plain
                    && run.status == Status::Done
                    && run.commands.is_empty()
            })
            .filter(|run| {
                self.in_cloud() || run.worktree.is_some() || shared.insert(run.folder.as_deref())
            })
            .collect()
    }

    /// What a run changed, if that was checked since it last worked.
    fn checked(&self, run: &Listed) -> Option<Option<Changes>> {
        let (at, changes) = self.changes.get(&run.id.id)?;
        (*at == run.updated_at).then_some(*changes)
    }

    /// Compare the latest runs with Git: again if the user asks, else only
    /// what is new. In the cloud that can start a pod, so there they ask.
    /// A check that failed is never taken for a run without changes.
    pub(super) fn check_changes(&mut self, again: bool, cx: &mut Context<Self>) {
        if self.checking.is_some() || self.project.is_none() || self.in_cloud() && !again {
            return;
        }
        let Some(main) = self.main.upgrade() else {
            return;
        };
        let app = main.read(cx);
        let service = self.store.service.clone();
        let client = self.store.client.clone().filter(|_| self.in_cloud());
        if self.in_cloud() && client.is_none() {
            return;
        }
        let todo: Vec<_> = self
            .reviewable(app)
            .into_iter()
            .take(CHECKED)
            .filter(|run| again || self.checked(run).is_none())
            .map(|run| (run.id.id.clone(), run.updated_at))
            .collect();
        if todo.is_empty() {
            return;
        }
        self.checking = Some(cx.spawn(async move |this, cx| {
            for (id, at) in todo {
                let (run, client, service) = (id.clone(), client.clone(), service.clone());
                let checked = tokio::spawn(async move {
                    let diff = match client {
                        Some(client) => client.changes(&run).await.ok(),
                        None => service.changes(&run).await.ok(),
                    };
                    diff.map(|diff| {
                        let lines = || diff.files.iter().filter_map(|file| file.lines);
                        Changes {
                            files: diff.files.len(),
                            added: lines().map(|(added, _)| added).sum(),
                            removed: lines().map(|(_, removed)| removed).sum(),
                        }
                    })
                })
                .await
                .ok()
                .flatten();
                let told = this.update(cx, |this, cx| {
                    this.changes.insert(id, (at, checked));
                    cx.notify();
                });
                if told.is_err() {
                    return;
                }
            }
            this.update(cx, |this, cx| {
                this.checking = None;
                // One that ended meanwhile was not among them.
                if this.tab == super::OVERVIEW {
                    this.check_changes(false, cx);
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn groups<'a>(&self, app: &'a Main) -> [Vec<Row<'a>>; 5] {
        let mut groups: [Vec<Row>; 5] = Default::default();
        let reviewable = self.reviewable(app);
        let lead = self.coordinator(app);
        for run in &app.list {
            if !self.contains(run) || run.coordinator || Some(&run.id) == lead.as_ref() {
                continue;
            }
            let changes = reviewable
                .iter()
                .any(|one| one.id == run.id)
                .then(|| self.checked(run).flatten())
                .flatten()
                .filter(|changes| changes.files > 0);
            let commands = !run.commands.is_empty();
            let group = Group::of(run.status, run.asks, commands, changes.is_some());
            groups[group as usize].push((run, changes));
        }
        groups
    }

    /// How many runs wait for the user, with the conversation.
    pub(super) fn waiting(&self, app: &Main) -> usize {
        app.list
            .iter()
            .filter(|run| self.contains(run) && (run.asks || run.status == Status::Asking))
            .count()
    }

    /// The project's conversation: how it is, its model, and the way into it.
    fn conversation(&self, lead: RunId, app: &Main, cx: &Context<Self>) -> Div {
        let listed = app.list.iter().find(|run| run.id == lead);
        let asks = listed.is_some_and(|run| run.asks || run.status == Status::Asking);
        let words = match listed {
            None => "It isn’t in your list of runs. It may have been deleted.".into(),
            Some(run) if asks => format!("Asked {}", since(run)),
            Some(run) if run.status == Status::Running => "Working".into(),
            Some(run) => match sidebar::status_words(run) {
                Some(words) => format!("{} {}", capital(words), since(run)),
                None => format!("Last active {}", since(run)),
            },
        };
        let mark = listed
            .filter(|run| run.status != Status::Moved)
            .and_then(|run| sidebar::status_mark(run, cx))
            .unwrap_or_else(|| {
                theme::icon(Extra::MessagesSquare, cx)
                    .small()
                    .into_any_element()
            });
        let button = match listed {
            None => Button::new("find-coordinator")
                .outline()
                .label("Check again")
                .disabled(self.busy)
                .on_click(cx.listener(|this, _, window, cx| this.open(window, cx))),
            Some(_) => Button::new("open-coordinator")
                .map(|button| match asks {
                    true => button.primary().label("Answer"),
                    false => button.outline().label("Continue"),
                })
                .accessibility_label("Open the project conversation")
                .on_click(cx.listener(move |_, _, _, cx| {
                    cx.emit(Open {
                        run: lead.clone(),
                        review: false,
                    })
                })),
        };
        let issue = listed.and_then(|run| app.conversation_issue(run, cx));
        let words = settings::words("Project conversation", words, cx)
            .min_w(px(180.))
            .children(issue.map(|issue| theme::note(cx).line_height(px(17.)).child(issue)));
        let picker = listed.map(|run| app.conversation_picker(run, self.main.clone(), cx));
        settings::row()
            .child(settings::lane(mark))
            .child(
                // Where there is no room for the model beside it, it is under it.
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .flex_wrap()
                    .gap_x(px(12.))
                    .gap_y(px(2.))
                    .child(words)
                    .children(picker.map(|picker| div().flex_none().mx(px(-8.)).child(picker))),
            )
            .child(button.small().flex_none())
    }

    /// The first message, in a box like the one every run has.
    fn first_message(&self, app: &Main, cx: &Context<Self>) -> Div {
        let theme = cx.theme();
        let (model, issue) = self.first_model(app, cx);
        let disabled =
            self.busy || issue.is_some() || self.prompt.read(cx).value().trim().is_empty();
        let from = match self.targets.as_slice() {
            [] => "They work in empty folders of their own.".into(),
            [Target::Repository { branch, .. }] => format!("They start from {branch}."),
            [_, _, ..] => "Each works in its own copy of one of them.".into(),
            _ => "They start from your last commit, each in its own copy.".into(),
        };
        let about = format!(
            "Say what should happen next. It proposes runs, which the reviewer checks and asks \
             you about when needed. Only those runs change files. {from}"
        );
        let start = Button::new("start-coordinator")
            .primary()
            .small()
            .flex_none()
            .label("Start conversation")
            .loading(self.starting)
            .disabled(disabled)
            .on_click(cx.listener(|this, _, window, cx| this.start(window, cx)));
        let message = v_flex()
            .w_full()
            .p(px(8.))
            .gap(px(4.))
            .rounded(px(14.))
            .border_1()
            .border_color(theme.input)
            .bg(theme.popover)
            .child(
                Textarea::new(&self.prompt)
                    .appearance(false)
                    .aria_label("Project message")
                    .disabled(self.busy),
            )
            .child(
                h_flex()
                    .flex_wrap()
                    .gap(px(8.))
                    .justify_between()
                    .child(self.first_picker(app, model, cx))
                    .child(start),
            );
        settings::section("Talk about the whole project", about, None, cx)
            .child(message)
            .children(issue.map(|text| {
                theme::notice(Icon::new(IconName::Info), theme.muted_foreground, text, cx)
            }))
            .children(self.refused.clone().map(|text| {
                let close = cx.listener(|this, _, _, cx| {
                    this.refused = None;
                    cx.notify();
                });
                theme::problem("conversation-error", text, close, cx)
            }))
    }

    /// What there is to say of a run that its group does not.
    fn detail(&self, run: &Listed, changes: Option<Changes>, group: Group) -> String {
        // One folder of several is named, and one alone is not.
        let from = location(run).filter(|_| self.targets.len() > 1);
        let from = from.map(|target| called(&target));
        let said = match group {
            Group::NeedsYou => Some(format!("Asked {}", since(run))),
            Group::Review => Some(match changes.map_or(0, |changes| changes.files) {
                1 => format!("Changed 1 file {}", since(run)),
                many => format!("Changed {many} files {}", since(run)),
            }),
            Group::Failed => Some(match &run.problem {
                Some(why) => why.clone(),
                None => capital(sidebar::status_words(run).unwrap_or("stopped")),
            }),
            Group::Working => match run.commands.len() {
                0 => None,
                1 => Some("A command is still running".into()),
                many => Some(format!("{many} commands are still running")),
            },
            Group::Finished => sidebar::status_words(run).map(capital),
        };
        match (said, from) {
            (Some(said), Some(from)) => format!("{said}, in {from}"),
            (said, from) => said.or(from).unwrap_or_default(),
        }
    }

    /// A run, which opens where it is pressed. `first` is whether it is the
    /// next thing for the user to do.
    fn row(&self, (run, changes): Row, group: Group, first: bool, cx: &Context<Self>) -> Div {
        let open = |review: bool| {
            let run = run.id.clone();
            cx.listener(move |_: &mut Self, _: &ClickEvent, _, cx| {
                let run = run.clone();
                cx.emit(Open { run, review });
            })
        };
        let mark = match group {
            Group::Review => theme::icon(Extra::GitCompare, cx).into_any_element(),
            _ => Some(run)
                .filter(|run| run.status != Status::Moved)
                .and_then(|run| sidebar::status_mark(run, cx))
                .unwrap_or_else(|| match run.status {
                    Status::Done if !run.commands.is_empty() => {
                        theme::icon(Extra::SquareTerminal, cx).into_any_element()
                    }
                    Status::Done => theme::icon(IconName::Check, cx).into_any_element(),
                    _ => div().into_any_element(),
                }),
        };
        let detail = self.detail(run, changes, group);
        let quiet = group == Group::Finished;
        let words = v_flex()
            .flex_1()
            .min_w_0()
            .gap(px(2.))
            .child(
                div()
                    .truncate()
                    .text_sm()
                    .line_height(px(20.))
                    .when(!quiet, |title| title.font_medium())
                    .child(run.title.clone()),
            )
            .when(!detail.is_empty(), |words| {
                let detail = div().truncate().child(detail);
                words.child(theme::note(cx).line_height(px(17.)).child(detail))
            });
        let end = match (group, changes) {
            (Group::NeedsYou, _) => {
                let answer = Button::new(SharedString::from(format!("answer-{}", run.id.id)))
                    .small()
                    .map(|button| match first {
                        true => button.primary(),
                        false => button.outline(),
                    })
                    .label("Answer")
                    .accessibility_label(format!("Answer {}", run.title))
                    // The keys have the row itself for that.
                    .tab_stop(false)
                    .on_click(open(false));
                settings::buttons().child(answer)
            }
            (_, Some(changes)) => {
                let review = Button::new(SharedString::from(format!("review-{}", run.id.id)))
                    .small()
                    .outline()
                    .label("Review")
                    .accessibility_label(format!("Review {}", run.title))
                    .on_click(open(true));
                h_flex()
                    .flex_none()
                    .gap(px(12.))
                    .child(tool::counts(changes.added, changes.removed, cx))
                    .child(settings::buttons().child(review))
            }
            _ => theme::note(cx)
                .flex_none()
                .w(px(32.))
                .text_right()
                .child(sidebar::ago(run.updated_at, sidebar::now())),
        };
        let label = match sidebar::status_words(run) {
            Some(words) => format!("{}, {words}", run.title),
            None => run.title.clone(),
        };
        let row = settings::row()
            .when(quiet, |row| row.py(px(8.)))
            .child(settings::lane(mark))
            .child(words)
            .when(run.worktree.is_some() && group != Group::Review, |row| {
                row.child(sidebar::copy_mark(cx))
            })
            .child(end);
        let press = Button::new(SharedString::from(format!("project-run-{}", run.id.id)))
            .accessibility_label(label)
            .on_click(open(false));
        settings::opens(row, press)
    }

    fn group(
        &self,
        group: Group,
        name: &'static str,
        rows: &[Row],
        action: Option<Button>,
        cx: &Context<Self>,
    ) -> Option<Div> {
        if rows.is_empty() {
            return None;
        }
        let most = match group {
            Group::Finished if !self.all_finished => FEW,
            _ => usize::MAX,
        };
        let left = rows.len().saturating_sub(most);
        let list = rows.iter().take(most);
        let list = list.map(|row| self.row(*row, group, false, cx));
        let more = (left > 0).then(|| {
            let more = Button::new("all-finished")
                .small()
                .ghost()
                .text_color(cx.theme().muted_foreground)
                .label(format!("Show {left} more"))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.all_finished = true;
                    cx.notify();
                }));
            h_flex().mx(px(-8.)).child(more)
        });
        Some(
            settings::section(name, "", action, cx)
                .child(settings::rows(list, cx))
                .children(more),
        )
    }

    /// What waits for the user, which is all that is amber here.
    fn needs_you(&self, lead: Option<Div>, rows: &[Row], cx: &Context<Self>) -> Option<Div> {
        if lead.is_none() && rows.is_empty() {
            return None;
        }
        let amber = cx.theme().warning;
        let led = lead.is_some();
        let rows = rows.iter().enumerate();
        let rows = rows.map(|(at, row)| self.row(*row, Group::NeedsYou, at == 0 && !led, cx));
        let card = settings::rows(lead.into_iter().chain(rows), cx)
            .border_color(amber.opacity(0.4))
            .bg(amber.opacity(0.05));
        Some(settings::section("Needs your answer", "", None, cx).child(card))
    }

    pub(super) fn overview(&self, app: &Main, cx: &Context<Self>) -> Div {
        let [needs, working, review, failed, finished] = self.groups(app);
        let empty = [&needs, &working, &review, &failed, &finished]
            .iter()
            .all(|rows| rows.is_empty());
        let reviewable = self.reviewable(app);
        let unread = reviewable
            .iter()
            .filter(|run| self.checked(run) == Some(None))
            .count();
        let check = Button::new("check-project-diffs")
            .small()
            .ghost()
            // So that its text ends where the card under it does.
            .mr(px(-8.))
            .text_color(cx.theme().muted_foreground)
            .label(match self.checking {
                Some(_) => "Checking…",
                None => "Check changes",
            })
            .tooltip(match self.in_cloud() {
                true => {
                    "Look for changes in the latest 8 runs. This can start runners in the cloud."
                }
                false => "Look again for changes in the latest 8 runs",
            })
            .disabled(self.checking.is_some() || reviewable.is_empty())
            .on_click(cx.listener(|this, _, _, cx| this.check_changes(true, cx)));
        // Over what was found, or else over the runs it would be found in.
        let (check, look) = match review.is_empty() {
            true => (None, Some(check)),
            false => (Some(check), None),
        };
        let lead = self.coordinator(app);
        let asks = app.list.iter().any(|run| {
            lead.as_ref() == Some(&run.id) && (run.asks || run.status == Status::Asking)
        });
        let (asked, talk) = match lead {
            Some(lead) if asks => (Some(self.conversation(lead, app, cx)), None),
            Some(lead) => {
                let talk = self.conversation(lead, app, cx);
                (None, Some(settings::rows([talk], cx)))
            }
            None => (None, Some(self.first_message(app, cx))),
        };
        let empty = empty.then(|| {
            theme::note(cx).child("No runs yet. Ask for one above, or start it yourself.")
        });
        let missed = (unread > 0).then(|| {
            theme::notice(
                Icon::new(IconName::CircleAlert),
                cx.theme().muted_foreground,
                match unread {
                    1 => "The changes of one finished run couldn’t be read. Open it to see why."
                        .into(),
                    _ => format!(
                        "The changes of {unread} finished runs couldn’t be read. Open them to see why."
                    ),
                },
                cx,
            )
        });
        v_flex()
            .gap(px(28.))
            .children(self.needs_you(asked, &needs, cx))
            .children(self.group(Group::Review, "Ready for review", &review, check, cx))
            .children(self.group(Group::Failed, "Stopped early", &failed, None, cx))
            .children(talk)
            .children(empty)
            .children(self.group(Group::Working, "Working", &working, None, cx))
            .children(self.group(Group::Finished, "Finished", &finished, look, cx))
            .children(missed)
    }
}

#[cfg(test)]
mod tests {
    use service::Status;

    use super::Group;

    #[test]
    fn runs_are_grouped_by_what_they_need() {
        for (status, asks, commands, changes, wanted) in [
            (Status::Running, true, false, false, Group::NeedsYou),
            (Status::Running, false, false, true, Group::Working),
            (Status::Done, false, true, true, Group::Working),
            (Status::Done, false, false, true, Group::Review),
            (Status::Done, false, false, false, Group::Finished),
            (Status::Stopped, false, false, true, Group::Finished),
            (Status::Limit, false, false, true, Group::Failed),
        ] {
            assert_eq!(Group::of(status, asks, commands, changes), wanted);
        }
    }
}
