//! Looking at Claude Code's local conversations is opt-in. The original
//! folder is a suggestion, not permission to start work there.

use std::cell::Cell;
use std::path::PathBuf;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::command::{Command, CommandItem, CommandState};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Sizable as _, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use service::{ClaudeSession, Service};

use crate::app::{App, end_of, short};
use crate::folders::NO_FOLDER;
use crate::runs::{Place, RunId};
use crate::theme;

pub const LABEL: &str = "Import from Claude Code";

struct Import {
    app: WeakEntity<App>,
    service: Service,
    list: Entity<CommandState>,
    sessions: Vec<ClaudeSession>,
    selected: Option<usize>,
    folder: Option<PathBuf>,
    confirm: FocusHandle,
    busy: bool,
    error: Option<SharedString>,
}

impl App {
    pub(crate) fn import_claude(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.finder.take().is_some() {
            self.focus_again(window, cx);
        }
        let app = cx.weak_entity();
        let service = self.runs.service().clone();
        let list = cx.new(|cx| CommandState::new(window, cx));
        let import = cx.new(|cx| {
            let reader = service.clone();
            let read = tokio::spawn(async move {
                let home = std::env::var_os("CLAUDE_CONFIG_DIR")
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from)
                    .or_else(|| std::env::home_dir().map(|home| home.join(".claude")))
                    .ok_or_else(|| anyhow::anyhow!("Could not find your home folder."))?;
                reader.claude_sessions(&home.join("projects")).await
            });
            cx.spawn(async move |this: WeakEntity<Import>, cx| {
                let found = read.await.map_err(anyhow::Error::from).flatten();
                this.update(cx, |this, cx| {
                    this.busy = false;
                    match found {
                        Ok(sessions) => this.sessions = sessions,
                        Err(error) => this.error = Some(error.to_string().into()),
                    }
                    cx.notify();
                })
                .ok();
            })
            .detach();
            Import {
                app,
                service,
                list: list.clone(),
                sessions: Vec::new(),
                selected: None,
                folder: None,
                confirm: cx.focus_handle(),
                busy: true,
                error: None,
            }
        });
        let first = Cell::new(true);
        window.open_dialog(cx, move |dialog, window, cx| {
            if first.replace(false) {
                list.update(cx, |list, cx| list.focus(window, cx));
            }
            dialog.title(LABEL).w(px(580.)).child(import.clone())
        });
    }
}

impl Import {
    fn open(&self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        window.close_dialog(cx);
        let run = RunId {
            place: Place::Here,
            id,
        };
        self.app
            .update(cx, |app, cx| app.show(Some(run), window, cx))
            .ok();
    }

    fn select(&mut self, at: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.sessions.get(at) else {
            return;
        };
        if let Some(id) = &session.imported {
            return self.open(id.clone(), window, cx);
        }
        self.selected = Some(at);
        self.folder = session.folder.clone().filter(|path| path.is_dir());
        self.confirm.focus(window, cx);
        cx.notify();
    }

    fn choose_folder(&mut self, cx: &mut Context<Self>) {
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Work in This Folder".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(chosen) = chosen.await else { return };
            this.update(cx, |this, cx| {
                match chosen {
                    Ok(Some(paths)) => this.folder = paths.into_iter().next(),
                    Ok(None) => return,
                    Err(error) => this.error = Some(error.to_string().into()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn copy(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(at) = self.selected.filter(|_| !self.busy) else {
            return;
        };
        self.busy = true;
        self.error = None;
        cx.notify();
        let (service, session, folder) = (
            self.service.clone(),
            self.sessions[at].clone(),
            self.folder.clone(),
        );
        let copy =
            tokio::spawn(async move { service.import_claude(&session, folder.as_deref()).await });
        cx.spawn_in(window, async move |this, cx| {
            let copied = copy.await.map_err(anyhow::Error::from).flatten();
            this.update_in(cx, |this, window, cx| {
                this.busy = false;
                match copied {
                    Ok(run) => this.open(run.id, window, cx),
                    Err(error) => this.error = Some(error.to_string().into()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn destination(&self, session: &ClaudeSession, cx: &mut Context<Self>) -> Div {
        let folder = self
            .folder
            .as_deref()
            .map(short)
            .unwrap_or_else(|| NO_FOLDER.into());
        let clear = self.folder.is_some().then(|| {
            Button::new("clear-folder")
                .ghost()
                .small()
                .icon(IconName::Close)
                .accessibility_label("Continue without a folder")
                .tooltip("Continue without a folder")
                .disabled(self.busy)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.folder = None;
                    cx.notify();
                }))
        });
        let choose = Button::new("choose-folder")
            .outline()
            .small()
            .label("Choose folder…")
            .disabled(self.busy)
            .on_click(cx.listener(|this, _, _, cx| this.choose_folder(cx)));
        let back = Button::new("back")
            .ghost()
            .label("Back")
            .disabled(self.busy)
            .on_click(cx.listener(|this, _, window, cx| {
                this.selected = None;
                this.error = None;
                this.list.update(cx, |list, cx| list.focus(window, cx));
                cx.notify();
            }));
        let copy = Button::new("copy-conversation")
            .primary()
            .track_focus(&self.confirm)
            .label(if self.busy { "Importing…" } else { "Import" })
            .disabled(self.busy)
            .on_click(cx.listener(|this, _, window, cx| this.copy(window, cx)));
        v_flex()
            .gap_3()
            .text_sm()
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(session.title.clone()),
            )
            .child(
                "This copies the text of your messages and Claude’s replies to this Mac. \
                 Files, images and tool activity stay in Claude Code. The original won’t change.",
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(theme::icon(IconName::Folder, cx))
                    .child(div().flex_1().min_w_0().child(folder))
                    .children(clear)
                    .child(choose),
            )
            .when(self.folder.is_none(), |this| {
                this.child(
                    theme::note(cx).child("You can choose a folder or continue without one."),
                )
            })
            .children(
                self.error
                    .clone()
                    .map(|error| theme::note(cx).text_color(cx.theme().danger).child(error)),
            )
            .child(h_flex().pt_2().justify_between().child(back).child(copy))
    }
}

impl Render for Import {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(at) = self.selected {
            return self.destination(&self.sessions[at], cx).into_any_element();
        }
        let empty = match (&self.error, self.busy, self.sessions.is_empty()) {
            (Some(error), _, _) => error.clone(),
            (_, true, _) => "Looking for conversations on this Mac…".into(),
            (_, _, true) => {
                "No conversations found in Claude Code’s projects folder on this Mac.".into()
            }
            _ => "No conversations match. Try another name or folder.".into(),
        };
        let this = cx.weak_entity();
        let zone = jiff::tz::TimeZone::system();
        Command::new(&self.list)
            .placeholder("Search by name or folder")
            .aria_label("Find a Claude Code conversation")
            .max_h((window.viewport_size().height - px(260.)).clamp(px(120.), px(380.)))
            .empty(move |_, _, cx| theme::note(cx).p_4().text_center().child(empty.clone()))
            .items(self.sessions.iter().map(|session| item(session, &zone)))
            .on_confirm(move |at, window, cx| {
                this.update(cx, |this, cx| this.select(at.row, window, cx))
                    .ok();
            })
            .into_any_element()
    }
}

fn item(session: &ClaudeSession, zone: &jiff::tz::TimeZone) -> CommandItem {
    let title = session.title.clone();
    let folder = session
        .folder
        .as_deref()
        .map(short)
        .unwrap_or_else(|| NO_FOLDER.into());
    let date = jiff::Timestamp::from_millisecond(session.modified)
        .ok()
        .map(|t| {
            t.to_zoned_datetime(zone.clone())
                .strftime("%b %-d, %Y %H:%M")
                .to_string()
        })
        .unwrap_or_default();
    let imported = session.imported.is_some();
    let label = format!("{title}, {folder}, {date}");
    let folder = end_of(&folder, 44);
    CommandItem::new().label(label).child(move |_, cx| {
        h_flex()
            .w_full()
            .py_1()
            .gap_3()
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(div().truncate().child(title.clone()))
                    .child(theme::note(cx).truncate().child(folder.clone())),
            )
            .when(imported, |row| row.child(theme::note(cx).child("Imported")))
            .child(theme::note(cx).child(date.clone()))
    })
}
