//! The machine runs in the cloud start on, for each repository: a script that
//! sets it up before the agent starts, and the variables and secrets its
//! commands get. The server keeps them, the secrets sealed; this Mac is shown
//! only their names.

use std::collections::BTreeMap;
use std::future::Future;

use api::{EnvironmentStatus, PushEnvironment};
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::dialog::{DialogAction, DialogClose, DialogFooter, DialogId};
use gpui_kit::component::input::{Input, InputState, Textarea, TextareaState};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Sizable as _, StyledExt as _, WindowExt as _, h_flex,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::cloud::{Cloud, Reach};
use crate::theme;

const ABOUT: &str = "What a run in the cloud starts with, for each repository: a script that \
    sets up its machine before the agent starts, such as mise install or npm ci, and the \
    variables and secrets its commands get. The server keeps the secrets sealed, no output \
    shows them, and this Mac is never shown them again.";

pub struct Environments {
    cloud: Cloud,
    /// As the server last said, once it has.
    kept: Option<Vec<EnvironmentStatus>>,
    busy: bool,
    error: Option<SharedString>,
    /// What is wrong with what is written in the dialog, or why the server
    /// would not keep it.
    wrong: Option<SharedString>,
    /// The dialog open now, which closes once the server has what it says.
    dialog: Option<DialogId>,
    /// Whether the server is being given what the dialog says.
    saving: bool,
    _watching: Task<()>,
}

impl Environments {
    pub fn new(cloud: Cloud, cx: &mut Context<Self>) -> Self {
        let mut states = cloud.state();
        let watching = cx.spawn(async move |this, cx| {
            loop {
                let answering = {
                    let state = states.borrow_and_update();
                    state.server.is_some() && state.reach == Reach::Answering
                };
                let shown = this.update(cx, |this, cx| {
                    if !answering {
                        this.kept = None;
                        cx.notify();
                    } else if this.kept.is_none() && !this.busy {
                        this.load(cx);
                    }
                });
                if shown.is_err() || states.changed().await.is_err() {
                    return;
                }
            }
        });
        Self {
            cloud,
            kept: None,
            busy: false,
            error: None,
            wrong: None,
            dialog: None,
            saving: false,
            _watching: watching,
        }
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.cloud.client() else {
            return;
        };
        self.work(async move { client.environments().await }, cx);
    }

    /// Do `work` with the server, then show the environments it gives.
    fn work(
        &mut self,
        work: impl Future<Output = api::Result<Vec<EnvironmentStatus>>> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        let work = tokio::spawn(work);
        self.busy = true;
        self.error = None;
        cx.spawn(async move |this, cx| {
            let done = work.await;
            this.update(cx, |this, cx| {
                this.busy = false;
                match done {
                    Ok(Ok(kept)) => this.kept = Some(kept),
                    Ok(Err(error)) => this.error = Some(error.message.into()),
                    Err(error) => this.error = Some(error.to_string().into()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Give the server what the dialog says, and close it once the server
    /// has it. If it fails, what was typed stays, with why.
    fn save(&mut self, push: PushEnvironment, window: &mut Window, cx: &mut Context<Self>) {
        let Some(client) = self.cloud.client() else {
            self.wrong = Some("No server is set up.".into());
            cx.notify();
            return;
        };
        self.saving = true;
        self.wrong = None;
        let work = tokio::spawn(async move {
            client.push_environment(&push).await?;
            client.environments().await
        });
        cx.spawn_in(window, async move |this, cx| {
            let done = work.await;
            this.update_in(cx, |this, window, cx| {
                this.saving = false;
                match done {
                    Ok(Ok(kept)) => {
                        this.kept = Some(kept);
                        if let Some(dialog) = this.dialog.take() {
                            window.close_dialog_by_id(dialog, cx);
                        }
                    }
                    Ok(Err(error)) => this.wrong = Some(error.message.into()),
                    Err(error) => this.wrong = Some(error.to_string().into()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Ask before forgetting `repo`'s, as its secrets go for good.
    fn ask_forget(&mut self, repo: String, window: &mut Window, cx: &mut Context<Self>) {
        let words = SharedString::from(format!(
            "The setup script, variables and secrets of {repo} are deleted from the server for \
             good: nobody can read the secrets back. Runs on it then start on the image as it is."
        ));
        let this = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let (this, repo) = (this.clone(), repo.clone());
            dialog
                .title("Forget this repository’s machine?")
                .description(words.clone())
                .ok_text("Forget")
                .ok_variant(ButtonVariant::Danger)
                .show_cancel(true)
                .on_ok(move |_, _, cx| {
                    this.update(cx, |this, cx| this.forget(repo.clone(), cx))
                        .ok();
                    true
                })
        });
    }

    fn forget(&mut self, repo: String, cx: &mut Context<Self>) {
        let Some(client) = self.cloud.client() else {
            return;
        };
        self.work(
            async move {
                client.forget_environment(&repo).await?;
                client.environments().await
            },
            cx,
        );
    }

    /// Write the environment of a repository, `old`'s or a new one's.
    fn open(
        &mut self,
        old: Option<EnvironmentStatus>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let changing = old.is_some();
        let old = old.unwrap_or_default();
        let repo = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("https://github.com/owner/repository")
                .default_value(old.repo.clone())
        });
        let area = |text: String, placeholder: &'static str, window: &mut Window, cx: &mut App| {
            cx.new(|cx| {
                let mut area = TextareaState::new(window, cx)
                    .auto_grow(3, 10)
                    .placeholder(placeholder);
                area.set_value(text, window, cx);
                area
            })
        };
        let script = area(old.script.clone(), "mise install\nnpm ci", window, cx);
        let variables = old
            .variables
            .iter()
            .map(|(name, value)| match value.contains('\n') {
                true => format!("{name}=\"{value}\"\n"),
                false => format!("{name}={value}\n"),
            });
        let variables = area(variables.collect(), "NODE_ENV=test", window, cx);
        let secrets = old.secrets.iter().map(|name| format!("{name}\n"));
        let secrets = area(secrets.collect(), "NPM_TOKEN=…", window, cx);
        let kept = old.secrets.clone();
        self.wrong = None;
        let this = cx.entity().downgrade();
        let dialog = window.open_dialog(cx, move |dialog, _, cx| {
            let wrong = this.upgrade().and_then(|this| this.read(cx).wrong.clone());
            let field = |name: &'static str, about: Option<&'static str>, cx: &App| {
                v_flex()
                    .pt_3()
                    .gap_1()
                    .child(div().text_sm().font_medium().child(name))
                    .children(about.map(|about| theme::note(cx).child(about)))
            };
            let boxed = |area: &Entity<TextareaState>, name: &'static str, cx: &App| {
                div()
                    .p_2()
                    .rounded(cx.theme().radius)
                    .border_1()
                    .border_color(cx.theme().input)
                    .font_family(cx.theme().mono_font_family.clone())
                    .child(Textarea::new(area).appearance(false).aria_label(name))
            };
            let (this, kept) = (this.clone(), kept.clone());
            let typed = (
                repo.clone(),
                script.clone(),
                variables.clone(),
                secrets.clone(),
            );
            dialog
                .title("A repository’s machine")
                .w(px(560.))
                .child(
                    field("Repository", None, cx)
                        .pt_0()
                        .child(Input::new(&repo).disabled(changing).aria_label("Repository")),
                )
                .child(field(
                    "Setup script",
                    Some(
                        "Runs with bash in the clone before the agent starts, once on each run’s \
                         machine. If it fails, the run does not start.",
                    ),
                    cx,
                ).child(boxed(&script, "Setup script", cx)))
                .child(field(
                    "Variables",
                    Some("One NAME=value a line."),
                    cx,
                ).child(boxed(&variables, "Variables", cx)))
                .child(field(
                    "Secrets",
                    Some(
                        "One NAME=value a line, or a value of several lines in quotes, such as \
                         a key: NAME=\"-----BEGIN… up to the closing quote. A name alone keeps \
                         the value the server has; one left out is forgotten.",
                    ),
                    cx,
                ).child(boxed(&secrets, "Secrets", cx)))
                .children(wrong.map(|wrong| {
                    div()
                        .pt_3()
                        .text_sm()
                        .text_color(cx.theme().danger)
                        .child(wrong)
                }))
                .footer(
                    DialogFooter::new()
                        .child(div().flex_none().child(
                            DialogClose::new().trigger(|button| button.outline().label("Cancel")),
                        ))
                        .child(div().flex_none().child(
                            DialogAction::new().child(Button::new("keep").primary().label("Save")),
                        )),
                )
                .on_ok(move |_, window, cx| {
                    let (repo, script, variables, secrets) = &typed;
                    let push = written(
                        repo.read(cx).value().as_ref(),
                        script.read(cx).value().as_ref(),
                        variables.read(cx).value().as_ref(),
                        secrets.read(cx).value().as_ref(),
                        &kept,
                    );
                    // It stays open until the server has it.
                    this.update(cx, |this, cx| {
                        if this.saving {
                            return;
                        }
                        match push.and_then(|push| new_one(this.kept.as_deref(), push, changing)) {
                            Ok(push) => this.save(push, window, cx),
                            Err(wrong) => {
                                this.wrong = Some(wrong.into());
                                cx.notify();
                            }
                        }
                    })
                    .ok();
                    false
                })
        });
        self.dialog = Some(dialog);
        cx.notify();
    }
}

/// `push`, unless it is a new one for a repository in `kept`, the list just
/// read: saving it would replace that one, its secrets and all.
fn new_one(
    kept: Option<&[EnvironmentStatus]>,
    push: PushEnvironment,
    changing: bool,
) -> Result<PushEnvironment, String> {
    let mut there = kept.unwrap_or_default().iter();
    if !changing && there.any(|status| api::repository(&status.repo) == api::repository(&push.repo))
    {
        return Err(format!(
            "{} is in the list already. Change it there.",
            push.repo
        ));
    }
    Ok(push)
}

/// What the user wrote in the dialog as what the server is given, or what is
/// wrong with it. `kept` names the secrets the server has.
fn written(
    repo: &str,
    script: &str,
    variables: &str,
    secrets: &str,
    kept: &[String],
) -> Result<PushEnvironment, String> {
    let variables = lines(variables, "variable")?
        .into_iter()
        .map(|(name, value)| match value {
            Some(value) => Ok((name, value)),
            None => Err(format!("Give {name} a value, as {name}=value.")),
        })
        .collect::<Result<_, _>>()?;
    let mut given = BTreeMap::new();
    for (name, value) in lines(secrets, "secret")? {
        if value.is_none() && !kept.contains(&name) {
            return Err(format!("Give the secret {name} a value, as {name}=value."));
        }
        given.insert(name, value);
    }
    let push = PushEnvironment {
        repo: repo.trim().to_owned(),
        script: script.trim().to_owned(),
        variables,
        secrets: given,
    };
    push.checked().map_err(|error| error.message)
}

/// Each line `NAME=value`, or `NAME` alone, of `text`. A value that opens
/// a quote it does not close goes on over the lines up to the one that ends
/// with it, as in a `.env` file, and is what is between the quotes. Blank
/// lines and those that start with # are left out.
fn lines(text: &str, what: &str) -> Result<BTreeMap<String, Option<String>>, String> {
    let mut named = BTreeMap::new();
    let mut lines = text.lines().map(|line| line.trim_end_matches('\r'));
    while let Some(line) = lines.next() {
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        let (name, value) = match line.split_once('=') {
            Some((name, value)) => (name.trim(), Some(value.to_owned())),
            None => (line.trim(), None),
        };
        let value = match value {
            Some(value) if value.starts_with('"') && !closed(&value[1..]) => {
                let mut whole = vec![value[1..].to_owned()];
                loop {
                    let Some(next) = lines.next() else {
                        return Err(format!(
                            "The value of the {what} {name} opens a quote it does not close."
                        ));
                    };
                    if let Some(last) = next.strip_suffix('"') {
                        whole.push(last.to_owned());
                        break;
                    }
                    whole.push(next.to_owned());
                }
                Some(whole.join("\n"))
            }
            value => value,
        };
        if named.insert(name.to_owned(), value).is_some() {
            return Err(format!("The {what} {name} is given twice."));
        }
    }
    Ok(named)
}

/// Whether the rest of a value that opened a quote closes it on its line.
fn closed(rest: &str) -> bool {
    rest.contains('"')
}

/// What a repository's machine has, in a line.
fn summary(status: &EnvironmentStatus) -> String {
    let mut parts = Vec::new();
    match status.script.lines().count() {
        0 => {}
        1 => parts.push("A setup script of 1 line.".to_owned()),
        many => parts.push(format!("A setup script of {many} lines.")),
    }
    if !status.variables.is_empty() {
        let names: Vec<&str> = status.variables.keys().map(String::as_str).collect();
        parts.push(format!("Variables: {}.", names.join(", ")));
    }
    if !status.secrets.is_empty() {
        parts.push(format!("Secrets: {}.", status.secrets.join(", ")));
    }
    if parts.is_empty() {
        return "Nothing set: runs start on the image as it is.".into();
    }
    parts.join(" ")
}

impl Render for Environments {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let list = match &self.kept {
            None => theme::note(cx)
                .child("Shown once the server answers.")
                .into_any_element(),
            Some(kept) if kept.is_empty() => theme::note(cx)
                .child("None yet: runs start on the image as it is.")
                .into_any_element(),
            Some(kept) => {
                let rows = kept.iter().enumerate().map(|(at, status)| {
                    let (change, forget) = (status.clone(), status.repo.clone());
                    h_flex()
                        .w_full()
                        .px(px(14.))
                        .py(px(10.))
                        .gap_3()
                        .items_start()
                        .when(at > 0, |row| row.border_t_1().border_color(theme.border))
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_1()
                                .child(theme::mono(cx).child(status.repo.clone()))
                                .child(theme::note(cx).child(summary(status))),
                        )
                        .child(
                            Button::new(("change-environment", at))
                                .small()
                                .outline()
                                .label("Change…")
                                .disabled(self.busy)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.open(Some(change.clone()), window, cx);
                                })),
                        )
                        .child(
                            Button::new(("forget-environment", at))
                                .small()
                                .ghost()
                                .label("Forget")
                                .disabled(self.busy)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.ask_forget(forget.clone(), window, cx);
                                })),
                        )
                });
                v_flex()
                    .w_full()
                    .rounded(theme.radius_lg)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.sidebar)
                    .children(rows)
                    .into_any_element()
            }
        };
        let error = self.error.clone().map(|error| {
            let close = cx.listener(|this, _, _, cx| {
                this.error = None;
                cx.notify();
            });
            theme::problem("environment-error", error, close, cx)
        });
        v_flex()
            .gap_3()
            .child(
                v_flex()
                    .gap(px(6.))
                    .child(div().text_sm().font_medium().child("Repositories"))
                    .child(theme::note(cx).max_w(px(620.)).child(ABOUT)),
            )
            .children(error)
            .child(list)
            .child(
                h_flex().child(
                    Button::new("add-environment")
                        .small()
                        .outline()
                        .label("Add a repository…")
                        .disabled(self.kept.is_none() || self.busy)
                        .on_click(cx.listener(|this, _, window, cx| this.open(None, window, cx))),
                ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{lines, new_one, summary, written};

    #[test]
    fn what_is_written_is_what_the_server_is_given() {
        let kept = ["OLD".to_owned()];
        let push = written(
            " https://github.com/team/repo.git ",
            "npm ci\n",
            "# for tests\nNODE_ENV=test\n\nURL=https://x.test/?a=b\n",
            "OLD\nNEW=n=1 long \n",
            &kept,
        )
        .unwrap();
        assert_eq!(push.repo, "https://github.com/team/repo");
        assert_eq!(push.script, "npm ci");
        assert_eq!(push.variables["URL"], "https://x.test/?a=b");
        assert_eq!(push.secrets["OLD"], None);
        assert_eq!(push.secrets["NEW"].as_deref(), Some("n=1 long "));

        let wrong = |variables: &str, secrets: &str| {
            written(
                "https://github.com/team/repo",
                "",
                variables,
                secrets,
                &kept,
            )
            .unwrap_err()
        };
        assert!(wrong("A", "").contains("Give A a value"));
        assert!(wrong("", "FRESH").contains("Give the secret FRESH a value"));
        assert!(wrong("A=1\nA=2", "").contains("given twice"));
        assert!(wrong("A=1", "A=2").contains("both a variable and a secret"));
        assert!(wrong("GH_TOKEN=x", "").contains("Grateful's own"));
        assert!(lines("a b=1", "variable").is_ok());
        assert!(wrong("a b=1", "").contains("cannot name a variable"));
    }

    #[test]
    fn a_repositorys_machine_is_said_in_a_line() {
        let mut status = api::EnvironmentStatus::default();
        assert!(summary(&status).starts_with("Nothing set"));
        status.script = "mise install\nnpm ci".into();
        status.variables.insert("NODE_ENV".into(), "test".into());
        status.secrets = vec!["NPM_TOKEN".into()];
        assert_eq!(
            summary(&status),
            "A setup script of 2 lines. Variables: NODE_ENV. Secrets: NPM_TOKEN."
        );
    }

    #[test]
    fn a_value_of_several_lines_is_taken_in_quotes_and_hidden_line_by_line() {
        let key = "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAAABG5vbmU\nAAAAC3NzaC1lZDI1NTE5AAAAIOlook\n-----END OPENSSH PRIVATE KEY-----";
        let secrets = format!("SSH_KEY=\"{key}\"\nAPI=\"quoted\" as typed\nTOKEN=\"one line\"\n");
        let push = written("https://github.com/team/repo", "", "", &secrets, &[]).unwrap();
        assert_eq!(push.secrets["SSH_KEY"].as_deref(), Some(key));
        // One line is as it was typed, quotes and all.
        assert_eq!(push.secrets["API"].as_deref(), Some("\"quoted\" as typed"));
        assert_eq!(push.secrets["TOKEN"].as_deref(), Some("\"one line\""));
        let open = written(
            "https://github.com/team/repo",
            "",
            "",
            "KEY=\"never closed\nmore",
            &[],
        );
        assert!(open.unwrap_err().contains("does not close"));

        // Shown a line at a time, as read_file numbers them, no line shows.
        let value = push.secrets["SSH_KEY"].clone().unwrap();
        let hidden = runner_core::commands::to_hide([("SSH_KEY".to_owned(), value)]);
        let numbered: String = key
            .lines()
            .enumerate()
            .map(|(at, line)| format!("{:>6}\t{line}\r\n", at + 1))
            .collect();
        let shown = runner_core::commands::hide(&numbered, &hidden);
        for line in key.lines() {
            assert!(!shown.contains(line), "{line:?} shows in {shown}");
        }
    }

    #[test]
    fn a_repository_in_the_list_is_not_added_again() {
        let push = written("https://GitHub.com/team/repo.git", "", "", "", &[]).unwrap();
        let kept = [api::EnvironmentStatus {
            repo: "https://github.com/team/repo".into(),
            ..Default::default()
        }];
        let refused = new_one(Some(&kept), push.clone(), false).unwrap_err();
        assert!(
            refused.contains("is in the list already. Change it there."),
            "{refused}"
        );
        assert!(new_one(Some(&kept), push.clone(), true).is_ok());
        assert!(new_one(Some(&[]), push, false).is_ok());
    }
}
