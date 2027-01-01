//! Working in the chosen folder itself or in a separate copy of it, for runs
//! on this Mac: choosing which, making the copy, and getting the work out.

use std::path::{Path, PathBuf};
use std::rc::Rc;

use gpui_kit::assets::IconName as Extra;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::command::CommandState;
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use runner_core::picture::Message;
use service::{Kept, Start, Starts, Worktree};

use crate::app::{Abort, App, at_work, end_of, folder_name, short};
use crate::folders::{folder_icon, under_way};
use crate::fuzzy;
use crate::manage::ask_text;
use crate::picker::{self, Foot, Group, Picker, Row};
use crate::repository::quiet;
use crate::runs::{Listed, RunId};
use crate::theme;

/// How the next run here works, and what there is to choose from.
pub struct Copies {
    list: Entity<CommandState>,
    open: bool,
    /// What a copy of the folder could start from. None if it can have none,
    /// or that is not known yet.
    starts: Option<Starts>,
    /// What the copy for the next run starts from. None if the run works in
    /// the folder itself.
    chosen: Option<Start>,
    making: Option<Making>,
    _reading: Task<()>,
}

/// A copy being made. Dropping it gives it up.
struct Making {
    name: String,
    /// How many hundredths are there.
    done: u8,
    _work: Task<()>,
}

impl Copies {
    pub fn new(window: &mut Window, cx: &mut Context<App>) -> Self {
        Self {
            list: cx.new(|cx| CommandState::new(window, cx)),
            open: false,
            starts: None,
            chosen: None,
            making: None,
            _reading: Task::ready(()),
        }
    }

    pub fn chosen(&self) -> Option<&Start> {
        self.chosen.as_ref()
    }

    pub fn is_making(&self) -> bool {
        self.making.is_some()
    }
}

/// How the last run started in `folder` worked, which the next one does too.
fn as_before(runs: &[Listed], folder: &Path) -> Option<Start> {
    let here = runs
        .iter()
        .filter(|run| run.folder.as_deref() == Some(folder));
    // Their ids are in the order they were started.
    let last = here.max_by(|one, other| one.id.id.cmp(&other.id.id))?;
    last.worktree.is_some().then_some(Start::Folder)
}

/// The ways to work that `query` finds.
fn choices(
    query: &str,
    starts: Option<&Starts>,
    chosen: Option<&Start>,
) -> Vec<Group<Option<Start>>> {
    let group = |label, rows: Vec<(Option<Start>, String, String)>| {
        let names = rows.iter().map(|(_, name, _)| &**name);
        let hits = fuzzy::search(query, names, picker::MOST);
        let rows = hits.into_iter().map(|hit| {
            let (goal, name, note) = rows[hit.at].clone();
            Row {
                checked: goal.as_ref() == chosen,
                // Under no heading, it has its own sign.
                icon: goal.is_none().then(|| Icon::new(IconName::Folder)),
                goal,
                name: name.into(),
                letters: hit.letters,
                note: note.into(),
                acts: false,
            }
        });
        Group {
            label,
            rows: rows.collect(),
            score: 0,
        }
    };
    let itself = (
        None,
        "The folder itself".into(),
        "Changes your files in place".into(),
    );
    let mut groups = vec![group(None, vec![itself])];
    if let Some(starts) = starts {
        let current = starts.current.as_ref();
        let now = current.map_or("What is checked out now", |name| name);
        let changes = match starts.changed {
            Some(0) => "as it is now".into(),
            Some(1) => "with 1 changed file".into(),
            Some(many) => format!("with {many} changed files"),
            None => "with your changes".into(),
        };
        let mut copies = vec![(Some(Start::Folder), now.to_owned(), changes)];
        for branch in &starts.branches {
            let note = match current == Some(branch) {
                // The same as the one before.
                true if starts.changed == Some(0) => continue,
                true => "as last committed",
                false => "",
            };
            let start = Start::Branch(branch.clone());
            copies.push((Some(start), branch.clone(), note.into()));
        }
        let label = "In a separate copy, starting from";
        groups.push(group(Some((Icon::new(Extra::GitBranch), label)), copies));
    }
    groups
}

/// `name`, or as much of it as has `most` letters.
fn start_of(name: &str, most: usize) -> String {
    match name.char_indices().nth(most) {
        Some((end, _)) => format!("{}…", &name[..end]),
        None => name.to_owned(),
    }
}

/// What a copy does not have.
fn left_out(starts: &Starts) -> String {
    let files = match starts.lists_files {
        true => "the files .worktreeinclude names",
        false => ".env files",
    };
    let submodules = match starts.submodules {
        true => " Submodules start empty.",
        false => "",
    };
    format!("A copy leaves behind what Git ignores, except {files}.{submodules}")
}

/// What became of the work, and how to get at it in the user's own folder.
fn where_it_is(kept: &Kept, worktree: &Worktree) -> String {
    let (branch, folder) = (&kept.branch, short(Path::new(&worktree.folder)));
    let mut words = format!(
        "The work is on the branch {branch} of {folder}, where your files are as they were. To \
         open it there: git switch {branch}"
    );
    if worktree.changes {
        words.push_str(
            "\nIt includes the changes you had not committed, so put your own aside first: git \
             stash -u",
        );
    }
    if !kept.left.is_empty() {
        words.push_str(&format!(
            "\nNot on it is what changed in {}, as those are repositories of their own.",
            kept.left.join(", ")
        ));
    }
    words
}

impl App {
    /// Have the next run here work in `folder`, the way the last one did.
    pub(crate) fn set_folder(&mut self, folder: Option<PathBuf>, cx: &mut Context<Self>) {
        if folder != self.folder {
            let before = folder.as_deref();
            self.copies.chosen = before.and_then(|folder| as_before(&self.list, folder));
            self.copies.starts = None;
            self.folder = folder;
        }
        self.read_starts(cx);
        cx.notify();
    }

    /// See what a copy of the folder could start from, as it is now.
    pub(crate) fn read_starts(&mut self, cx: &mut Context<Self>) {
        let Some(folder) = self.folder.clone() else {
            // The one chosen before may still be read.
            self.copies._reading = Task::ready(());
            return;
        };
        let service = self.runs.service().clone();
        let read = tokio::spawn(async move { service.starts(&folder).await });
        self.copies._reading = cx.spawn(async move |this, cx| {
            let Ok(starts) = read.await else { return };
            this.update(cx, |this, cx| {
                if starts.is_none() {
                    this.copies.chosen = None;
                }
                this.copies.starts = starts;
                cx.notify();
            })
            .ok();
        });
    }

    /// Whether the next run works in the folder itself or in a copy. Nothing
    /// if it can only be the folder.
    pub(crate) fn render_copies(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let Copies {
            list,
            open,
            starts,
            chosen,
            ..
        } = &self.copies;
        if starts.is_none() && chosen.is_none() {
            return None;
        }
        let (icon, label) = match chosen {
            None => (Icon::new(IconName::Folder), "In the folder".into()),
            Some(Start::Folder) => (Icon::new(Extra::GitBranch), "In a copy".into()),
            Some(Start::Branch(branch)) => {
                let label = format!("In a copy from {}", start_of(branch, 36));
                (Icon::new(Extra::GitBranch), SharedString::from(label))
            }
        };
        let foot = starts.as_ref().map(|starts| {
            let words = SharedString::from(left_out(starts));
            let foot: Foot = Rc::new(move |_, cx| {
                theme::note(cx)
                    .w_full()
                    .px_3()
                    .py_2()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .whitespace_normal()
                    .child(words.clone())
                    .into_any_element()
            });
            foot
        });
        let picker = Picker {
            id: "copies",
            button: quiet("copy", icon, cx)
                .label(label.clone())
                .accessibility_label(format!("Works: {label}"))
                .tooltip("Whether it works in your folder or in a separate copy"),
            list: list.clone(),
            open: *open,
            placeholder: "Find a branch",
            empty: "No branch matches".into(),
            groups: choices(&list.read(cx).query(cx), starts.as_ref(), chosen.as_ref()),
            foot,
        };
        let (this, typed, picked) = (cx.weak_entity(), cx.weak_entity(), cx.weak_entity());
        let picker = picker.render(
            move |open, window, cx| {
                this.update(cx, |this, cx| this.open_copies(open, window, cx))
                    .ok();
            },
            move |cx| drop(typed.update(cx, |_, cx| cx.notify())),
            move |goal, window, cx| {
                picked
                    .update(cx, |this, cx| {
                        this.copies.open = false;
                        this.copies.chosen = goal;
                        this.focus_again(window, cx);
                    })
                    .ok();
            },
            cx,
        );
        Some(picker.into_any_element())
    }

    fn open_copies(&mut self, open: bool, window: &mut Window, cx: &mut Context<Self>) {
        if open == self.copies.open {
            return;
        }
        self.copies.open = open;
        if !open {
            self.focus_again(window, cx);
            return;
        }
        let list = self.copies.list.clone();
        list.update(cx, |list, cx| list.set_query("", window, cx));
        self.read_starts(cx);
        cx.notify();
    }

    /// That another run is at work where the next one would be.
    pub(crate) fn shared_folder(&self) -> Option<&'static str> {
        let folder = self.folder.as_ref()?;
        if self.copies.chosen.is_some() || self.copies.starts.is_none() {
            return None;
        }
        let there = |run: &&Listed| {
            let inside = run.folder.as_ref().is_some_and(|other| {
                // One can be in a part of what the other has.
                other.starts_with(folder) || folder.starts_with(other)
            });
            inside && run.worktree.is_none() && at_work(run)
        };
        self.list.iter().find(there)?;
        Some(
            "Another run is at work in this folder. In a separate copy, this one would not get \
             in its way.",
        )
    }

    /// Start a run in a copy of `folder`. What is asked stays in the message
    /// box until the run is there.
    pub(crate) fn start_in_copy(
        &mut self,
        folder: PathBuf,
        start: Start,
        message: Message,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let name = folder_name(&folder);
        let (runs, asked) = (self.runs.clone(), message.clone());
        let (sender, mut parts) = tokio::sync::watch::channel(0);
        let work = tokio::spawn(async move {
            let tell = move |part| {
                sender.send_replace(part);
            };
            runs.create_in_copy(&folder, &start, asked, tell).await
        });
        let stop = Abort(work.abort_handle());
        let work = cx.spawn_in(window, async move |this, cx| {
            let _stop = stop;
            while parts.changed().await.is_ok() {
                let part = *parts.borrow_and_update();
                this.update(cx, |this, cx| {
                    if let Some(making) = &mut this.copies.making {
                        making.done = part;
                    }
                    cx.notify();
                })
                .ok();
            }
            let made = work.await.map_err(anyhow::Error::from).flatten();
            this.update_in(cx, |this, window, cx| {
                this.copies.making = None;
                let Some(run) = this.done(made, cx) else {
                    return;
                };
                this.was_sent(None, &message, window, cx);
                this.show_started(run, window, cx);
            })
            .ok();
        });
        self.error = None;
        self.copies.making = Some(Making {
            name,
            done: 0,
            _work: work,
        });
        cx.notify();
    }

    /// How far the copy being made is, if there is one.
    pub(crate) fn render_making(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let making = self.copies.making.as_ref()?;
        let words = match making.done {
            0 => format!("Making a copy of {}…", making.name),
            100 => format!("Making a copy of {}, almost done…", making.name),
            part => format!("Making a copy of {}, {part}%…", making.name),
        };
        let stop = cx.listener(|this, _, _, cx| {
            this.copies.making = None;
            cx.notify();
        });
        Some(under_way("making", words, stop, cx))
    }

    /// The folder that was made for `run`, a copy or one of its own, and what
    /// can be done with it. In a `small` window only its sign is there.
    pub(crate) fn render_copy(
        &self,
        run: &Listed,
        small: bool,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        let (label, icon, about, path) = match (&run.worktree, &run.workspace) {
            (Some(copy), _) => {
                let label = match &copy.branch {
                    Some(branch) => format!("Copy on {branch}"),
                    None => format!("Copy from {}", copy.from),
                };
                let about = "The separate copy this run works in";
                let icon = Icon::new(Extra::GitBranch);
                (label, icon, about, PathBuf::from(&copy.root))
            }
            // A project's conversation has no use for its own.
            (None, Some(own)) if run.plain && !run.coordinator => {
                let about = "The folder made for this run";
                (run.source.clone(), folder_icon(None), about, own.clone())
            }
            _ => return None,
        };
        let label = SharedString::from(label);
        let (in_copy, working) = (run.worktree.is_some(), at_work(run));
        let (app, run) = (cx.entity().downgrade(), run.id.clone());
        let button = Button::new("copy-menu")
            .ghost()
            .small()
            .max_w(px(260.))
            .accessibility_label(label.clone())
            .tooltip(match small {
                true => label.clone(),
                false => about.into(),
            })
            .child(
                h_flex()
                    .min_w_0()
                    .gap_1()
                    .text_size(theme::SMALL)
                    .text_color(cx.theme().muted_foreground)
                    .child(theme::icon(icon, cx))
                    .when(!small, |this| {
                        this.child(div().min_w_0().truncate().child(label))
                    }),
            )
            .dropdown_caret(true)
            .dropdown_menu(move |menu, _, _| {
                let (app, run) = (app.clone(), run.clone());
                let (shown, copied) = (path.clone(), path.display().to_string());
                menu.max_w(px(460.))
                    .label(end_of(&short(&path), 56))
                    .item(
                        PopupMenuItem::new("Show in Finder")
                            .on_click(move |_, _, cx| cx.reveal_path(&shown)),
                    )
                    .item(
                        PopupMenuItem::new("Copy its path").on_click(move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copied.clone()));
                        }),
                    )
                    .when(in_copy, |menu| {
                        menu.separator().item(
                            PopupMenuItem::new(match working {
                                true => "Put the work on a branch, once it is done",
                                false => "Put the work on a branch…",
                            })
                            .disabled(working)
                            .on_click(move |_, window, cx| {
                                app.update(cx, |this, cx| this.ask_branch(run.clone(), window, cx))
                                    .ok();
                            }),
                        )
                    })
            });
        // Gives way before the bar gets too long.
        Some(match small {
            true => div().flex_none().child(button),
            false => div().min_w(px(60.)).child(button),
        })
    }

    /// Ask which branch the work in the run's copy should be on.
    fn ask_branch(&mut self, run: RunId, window: &mut Window, cx: &mut Context<Self>) {
        let (service, id) = (self.runs.service().clone(), run.id.clone());
        let name = tokio::spawn(async move { service.branch_name(&id).await });
        cx.spawn_in(window, async move |this, cx| {
            let name = name.await.map_err(anyhow::Error::from).flatten();
            this.update_in(cx, |this, window, cx| {
                let Some(name) = this.done(name, cx) else {
                    return;
                };
                let listed = this.list.iter().find(|listed| listed.id == run);
                let Some(folder) = listed.map(|listed| listed.source.clone()) else {
                    return;
                };
                let about = format!(
                    "Everything in the copy is committed to this branch of {folder}. Your files \
                     there stay as they are."
                );
                let app = cx.entity().downgrade();
                // Where the keys go again after the question.
                this.focus_again(window, cx);
                ask_text(
                    "Put the work on a branch",
                    Some(about.into()),
                    "Put on branch",
                    name,
                    move |name, cx| {
                        app.update(cx, |this, cx| this.put_on_branch(run.clone(), name, cx))
                            .ok();
                    },
                    window,
                    cx,
                );
            })
            .ok();
        })
        .detach();
    }

    fn put_on_branch(&mut self, run: RunId, name: String, cx: &mut Context<Self>) {
        let (service, id) = (self.runs.service().clone(), run.id.clone());
        let kept = tokio::spawn(async move { service.put_on_branch(&id, &name).await });
        cx.spawn(async move |this, cx| {
            let kept = kept.await.map_err(anyhow::Error::from).flatten();
            this.update(cx, |this, cx| {
                if let Some(kept) = this.done(kept, cx)
                    && let Some(listed) = this.shown_run(cx).filter(|shown| shown.id == run)
                    && let Some(worktree) = &listed.worktree
                {
                    this.note = Some(where_it_is(&kept, worktree).into());
                }
            })
            .ok();
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use service::{Kept, Start, Starts, Status, Worktree};

    use super::{as_before, choices, where_it_is};
    use crate::runs::{Listed, Place, RunId};

    fn worktree() -> Worktree {
        Worktree {
            folder: "/code/web".into(),
            root: "/copies/1/web".into(),
            from: "main".into(),
            start: "0".repeat(40),
            changes: false,
            empty: Vec::new(),
            branch: None,
        }
    }

    #[test]
    fn a_folder_is_worked_in_as_it_was_the_last_time() {
        let run = |id: &str, folder: &str, copy: bool| Listed {
            id: RunId {
                place: Place::Here,
                id: id.into(),
            },
            title: String::new(),
            source: folder.into(),
            plain: false,
            folder: Some(folder.into()),
            repository: None,
            coordinator: false,
            project: None,
            delegated: false,
            workspace: None,
            worktree: copy.then(worktree),
            model: String::new(),
            effort: None,
            status: Status::Done,
            asks: false,
            problem: None,
            commands: Vec::new(),
            subagent_names: Default::default(),
            unread: false,
            updated_at: 0,
        };
        // The one last written to is first, whenever it was started.
        let runs = [
            run("1", "/code/web", false),
            run("3", "/code/web", true),
            run("4", "/code/almanac", false),
            run("2", "/code/web", false),
        ];
        let before = |folder: &str| as_before(&runs, Path::new(folder));
        assert_eq!(before("/code/web"), Some(Start::Folder));
        assert_eq!(before("/code/almanac"), None);
        assert_eq!(before("/code/new"), None);
    }

    #[test]
    fn a_copy_says_whether_it_has_what_is_not_committed() {
        let mut starts = Starts {
            current: Some("main".into()),
            changed: Some(3),
            branches: vec!["main".into(), "fix/leap-year".into()],
            ..Default::default()
        };
        let find = |query: &str, starts: &Starts| -> Vec<(Option<Start>, String)> {
            let groups = choices(query, Some(starts), None);
            let rows = groups.into_iter().flat_map(|group| group.rows);
            rows.map(|row| (row.goal, format!("{} {}", row.name, row.note)))
                .collect()
        };
        let branch = |name: &str| Some(Start::Branch(name.into()));
        assert_eq!(
            find("", &starts),
            [
                (None, "The folder itself Changes your files in place".into()),
                (Some(Start::Folder), "main with 3 changed files".into()),
                (branch("main"), "main as last committed".into()),
                (branch("fix/leap-year"), "fix/leap-year ".into()),
            ]
        );
        assert_eq!(find("leap", &starts).len(), 1);
        // Nothing to leave out, so that is no choice.
        starts.changed = Some(0);
        assert_eq!(find("", &starts).len(), 3);
        starts.changed = None;
        assert_eq!(find("", &starts)[1].1, "main with your changes");
        // Only the folder until it is known what else there is.
        assert_eq!(choices("", None, Some(&Start::Folder)).len(), 1);
    }

    #[test]
    fn the_way_to_the_work_is_told_with_what_is_in_the_way() {
        let mut worktree = worktree();
        let mut kept = Kept {
            branch: "fix".into(),
            left: Vec::new(),
        };
        let words = where_it_is(&kept, &worktree);
        assert!(words.contains("branch fix of /code/web"), "{words}");
        assert!(!words.contains("stash") && !words.contains("Not on it"));
        worktree.changes = true;
        kept.left = vec!["library".into()];
        let words = where_it_is(&kept, &worktree);
        assert!(words.contains("git stash -u"), "{words}");
        assert!(words.contains("changed in library"), "{words}");
    }
}
