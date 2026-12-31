//! Where a project stands: its conversation, and its runs by what they need.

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

use super::{Open, Page, WORKSPACES};
use crate::app::App as Main;
use crate::runs::{Listed, RunId};
use crate::{sidebar, theme};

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
    const ALL: [(Self, &'static str); 5] = [
        (Self::NeedsYou, "Needs you"),
        (Self::Working, "Working"),
        (Self::Review, "Ready for review"),
        (Self::Failed, "Stopped early"),
        (Self::Finished, "Finished"),
    ];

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

type Row<'a> = (&'a Listed, Option<usize>);

fn since(run: &Listed) -> String {
    match sidebar::ago(run.updated_at, sidebar::now()) {
        ago if ago == "now" => "just now".into(),
        ago => format!("{ago} ago"),
    }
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
                    && run.status == Status::Done
                    && run.commands.is_empty()
            })
            .filter(|run| {
                self.in_cloud() || run.worktree.is_some() || shared.insert(run.folder.as_deref())
            })
            .collect()
    }

    /// How many files a run changed, if that was checked since it last worked.
    fn checked(&self, run: &Listed) -> Option<Option<usize>> {
        let (at, files) = self.changes.get(&run.id.id)?;
        (*at == run.updated_at).then_some(*files)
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
                    diff.map(|d| d.files.len())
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
            let files = reviewable
                .iter()
                .any(|one| one.id == run.id)
                .then(|| self.checked(run).flatten())
                .flatten()
                .filter(|files| *files > 0);
            let commands = !run.commands.is_empty();
            let group = Group::of(run.status, run.asks, commands, files.is_some());
            groups[group as usize].push((run, files));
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

    fn conversation(&self, lead: RunId, app: &Main, cx: &Context<Self>) -> Div {
        let theme = cx.theme();
        let listed = app.list.iter().find(|run| run.id == lead);
        let asks = listed.is_some_and(|run| run.asks || run.status == Status::Asking);
        let words = match listed {
            _ if asks => "Waiting for your answer".into(),
            None => "It isn’t in your list of runs. It may have been deleted.".into(),
            Some(run) => match sidebar::status_words(run) {
                Some(words) => {
                    let mut words = words.to_owned();
                    words[..1].make_ascii_uppercase();
                    format!("{words} · {}", since(run))
                }
                None => format!("Last active {}", since(run)),
            },
        };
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
        h_flex()
            .w_full()
            .gap_3()
            .p_3()
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(if asks {
                theme.warning.opacity(0.5)
            } else {
                theme.border
            })
            .child(theme::tile(cx).child(theme::icon(Extra::MessagesSquare, cx).small()))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .text_sm()
                            .font_semibold()
                            .truncate()
                            .child("Project conversation"),
                    )
                    .child(
                        h_flex()
                            .gap_1p5()
                            .children(
                                listed
                                    .filter(|run| run.status != Status::Moved)
                                    .and_then(|run| sidebar::status_mark(run, cx)),
                            )
                            .child(theme::note(cx).flex_1().min_w_0().child(words)),
                    )
                    .when_some(listed, |col, run| {
                        col.child(h_flex().child(app.conversation_picker(
                            run,
                            self.main.clone(),
                            cx,
                        )))
                        .children(
                            app.conversation_issue(run, cx)
                                .map(|text| theme::note(cx).child(text)),
                        )
                    }),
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
            [Target::Repository { branch, .. }] => format!("They start from {branch}."),
            [_, _, ..] => "Each proposal names one workspace. Runs work in separate copies.".into(),
            _ => "They start from your last commit, in a copy of their own.".into(),
        };
        v_flex()
            .gap_2()
            .child(
                div()
                    .text_sm()
                    .font_semibold()
                    .child("Talk about the whole project"),
            )
            .child(
                v_flex()
                    .w_full()
                    .p_2()
                    .gap_1()
                    .rounded(px(14.))
                    .border_1()
                    .border_color(theme.input)
                    .bg(theme.background)
                    .child(
                        Textarea::new(&self.prompt)
                            .appearance(false)
                            .aria_label("Project message")
                            .disabled(self.busy),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .flex_wrap()
                            .justify_between()
                            .child(self.first_picker(app, model, cx))
                            .child(
                                Button::new("start-coordinator")
                                    .primary()
                                    .small()
                                    .flex_none()
                                    .label("Start conversation")
                                    .loading(self.starting)
                                    .disabled(disabled)
                                    .on_click(
                                        cx.listener(|this, _, window, cx| this.start(window, cx)),
                                    ),
                            ),
                    ),
            )
            .children(issue.map(|text| theme::notice(Icon::new(IconName::Info), theme.muted_foreground, text, cx)))
            .children(self.refused.clone().map(|text| {
                theme::problem(
                    "conversation-error",
                    text,
                    cx.listener(|this, _, _, cx| {
                        this.refused = None;
                        cx.notify();
                    }),
                    cx,
                )
            }))
            .child(theme::note(cx).child(format!(
                "It reads the runs below and suggests new ones. Nothing starts until you allow it, and only those runs change files. {from}"
            )))
    }

    fn row(
        &self,
        (run, files): Row,
        group: Group,
        first: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let id = run.id.clone();
        let review = id.clone();
        let words = sidebar::status_words(run);
        let ago = sidebar::ago(run.updated_at, sidebar::now());
        // The heading already says how those above are.
        let info = match words.filter(|_| matches!(group, Group::Failed | Group::Finished)) {
            Some(words) => format!("{words} · {ago}"),
            None => ago,
        };
        let detail = match run.commands.len() {
            _ if group == Group::Failed => run.problem.clone(),
            1 if group == Group::Working => Some("A command is still running".into()),
            count if count > 1 && group == Group::Working => {
                Some(format!("{count} commands are still running"))
            }
            _ => None,
        };
        let detail = if self.targets.len() > 1 {
            Some(match detail {
                Some(detail) => format!("{} · {detail}", run.source),
                None => run.source.clone(),
            })
        } else {
            detail
        };
        let label = match words {
            Some(words) => format!("{}, {words}", run.title),
            None => run.title.clone(),
        };
        h_flex()
            .w_full()
            .gap_1()
            .when(!first, |row| {
                row.border_t_1().border_color(cx.theme().border)
            })
            .child(
                Button::new(SharedString::from(format!("project-run-{}", id.id)))
                    .ghost()
                    .accessibility_label(label)
                    .flex_1()
                    .min_w_0()
                    .px_2()
                    .h(if detail.is_some() { px(52.) } else { px(38.) })
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(Open {
                            run: id.clone(),
                            review: false,
                        })
                    }))
                    .children(
                        Some(run)
                            .filter(|run| run.status != Status::Moved)
                            .and_then(|run| sidebar::status_mark(run, cx)),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .items_start()
                            .child(div().w_full().truncate().text_sm().child(run.title.clone()))
                            .children(
                                detail.map(|detail| {
                                    theme::note(cx).w_full().truncate().child(detail)
                                }),
                            ),
                    )
                    .when(run.worktree.is_some(), |row| {
                        row.child(sidebar::copy_mark(cx))
                    })
                    .child(theme::note(cx).flex_none().child(info)),
            )
            .children(files.map(|count| {
                Button::new(SharedString::from(format!("review-{}", review.id)))
                    .small()
                    .outline()
                    .flex_none()
                    .mr_1()
                    .label(match count {
                        1 => "Review 1 file".into(),
                        _ => format!("Review {count} files"),
                    })
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(Open {
                            run: review.clone(),
                            review: true,
                        })
                    }))
            }))
    }

    fn group(&self, group: Group, label: &'static str, rows: &[Row], cx: &Context<Self>) -> Div {
        let theme = cx.theme();
        let urgent = group == Group::NeedsYou;
        let most = match group {
            Group::Finished if !self.all_finished => FEW,
            _ => usize::MAX,
        };
        let left = rows.len().saturating_sub(most);
        let list = rows
            .iter()
            .take(most)
            .enumerate()
            .map(|(at, row)| self.row(*row, group, at == 0, cx));
        v_flex()
            .gap_1()
            .child(
                h_flex()
                    .gap_2()
                    .px_2()
                    .child(
                        div()
                            .text_size(theme::SMALL)
                            .font_medium()
                            .text_color(match group {
                                Group::NeedsYou => theme.warning,
                                Group::Failed => theme.danger,
                                _ => theme.foreground,
                            })
                            .child(label),
                    )
                    .child(theme::note(cx).child(rows.len().to_string())),
            )
            .child(
                v_flex()
                    .border_1()
                    .rounded(theme.radius)
                    .border_color(if urgent {
                        theme.warning.opacity(0.5)
                    } else {
                        theme.border
                    })
                    .children(list),
            )
            .when(left > 0, |parts| {
                parts.child(
                    h_flex().child(
                        Button::new("all-finished")
                            .small()
                            .ghost()
                            .label(format!("Show {left} more"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.all_finished = true;
                                cx.notify();
                            })),
                    ),
                )
            })
    }

    pub(super) fn overview(&self, app: &Main, cx: &Context<Self>) -> Div {
        let groups = self.groups(app);
        let reviewable = self.reviewable(app);
        let unread = reviewable
            .iter()
            .filter(|run| self.checked(run) == Some(None))
            .count();
        let check = Button::new("check-project-diffs")
            .small()
            .ghost()
            .label(if self.checking.is_some() {
                "Checking…"
            } else {
                "Check changes"
            })
            .tooltip(if self.in_cloud() {
                "Look for changes in the latest 8 runs. This can start runners in the cloud."
            } else {
                "Look again for changes in the latest 8 runs"
            })
            .disabled(self.checking.is_some() || self.project.is_none() || reviewable.is_empty())
            .on_click(cx.listener(|this, _, _, cx| this.check_changes(true, cx)));
        let new = Button::new("project-new-run")
            .small()
            .outline()
            .icon(IconName::Plus)
            .label(if self.targets.len() > 1 {
                "New run…"
            } else {
                "New run"
            })
            .accessibility_label(format!("Start a run in {}", self.name))
            .on_click(
                cx.listener(|this, _, window, cx| match this.targets.as_slice() {
                    [one] => this.new_in(one, window, cx),
                    _ => this.select(WORKSPACES, window, cx),
                }),
            );
        let mut list = v_flex().gap_4().child(
            h_flex()
                .gap_2()
                .justify_between()
                .child(div().text_sm().font_semibold().child("Runs"))
                .child(h_flex().gap_1().child(check).child(new)),
        );
        if unread > 0 {
            list = list.child(theme::notice(
                Icon::new(IconName::CircleAlert),
                cx.theme().warning,
                match unread {
                    1 => "The changes of one finished run couldn’t be read. Open it to see why."
                        .into(),
                    _ => format!(
                        "The changes of {unread} finished runs couldn’t be read. Open them to see why."
                    ),
                },
                cx,
            ));
        }
        if groups.iter().all(Vec::is_empty) {
            list = list.child(theme::note(cx).child(
                "No runs yet. Ask for one in the conversation above, or start it yourself.",
            ));
        }
        for (group, label) in Group::ALL {
            let rows = &groups[group as usize];
            if !rows.is_empty() {
                list = list.child(self.group(group, label, rows, cx));
            }
        }
        let talk = match self.coordinator(app) {
            Some(lead) => Some(self.conversation(lead, app, cx)),
            None => self.project.is_some().then(|| self.first_message(app, cx)),
        };
        v_flex().gap_6().children(talk).child(list)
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
