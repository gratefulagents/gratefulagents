//! Choosing the folder a run on this Mac works in, or none: one used before,
//! any other, or a repository from GitHub, which is cloned if it is not here
//! yet.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use gpui_kit::assets::IconName as Extra;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::command::CommandState;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use runner_core::github::Repo;

use crate::app::{Abort, App, end_of, folder_name, short};
use crate::fuzzy;
use crate::git;
use crate::picker::{self, Group, Picker, Row};
use crate::repository::{quiet, repos_foot, token_group};
use crate::settings;
use crate::sidebar::now;
use crate::theme::Spinner;

/// How many folders are listed while nothing is typed.
const RECENT: usize = 6;
/// How many folders are looked at for what they are clones of.
const LOOKED_AT: usize = 40;
/// What a run has in place of a folder's name if the user chose none.
pub const NO_FOLDER: &str = "No folder";

/// The list of folders, and what it knows.
pub struct Folders {
    list: Entity<CommandState>,
    open: bool,
    /// The clones here, by their repositories' [`git::key`].
    clones: HashMap<String, PathBuf>,
    cloning: Option<Cloning>,
    _looking: Task<()>,
}

/// A clone being made. Dropping it gives it up.
struct Cloning {
    name: SharedString,
    /// How many hundredths have arrived.
    arrived: u8,
    /// Whether the next run here is still for it.
    wanted: bool,
    _work: Task<()>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Goal {
    Folder(Option<PathBuf>),
    /// A repository's address.
    Repo(String),
    Other,
    Token,
}

impl Folders {
    pub fn new(window: &mut Window, cx: &mut Context<App>) -> Self {
        Self {
            list: cx.new(|cx| CommandState::new(window, cx)),
            open: false,
            clones: HashMap::new(),
            cloning: None,
            _looking: Task::ready(()),
        }
    }

    pub fn is_cloning(&self) -> bool {
        self.cloning.is_some()
    }

    /// The next run is for something else than the clone being made.
    pub fn leave_clone(&mut self) {
        if let Some(cloning) = &mut self.cloning {
            cloning.wanted = false;
        }
    }
}

/// The sign of `folder`, or of having none.
pub fn folder_icon(folder: Option<&Path>) -> Icon {
    match folder {
        Some(_) => Icon::new(IconName::Folder),
        None => Icon::new(Extra::SquareDashed),
    }
}

/// What there is to choose from that `query` finds.
fn choices(
    query: &str,
    folders: &[PathBuf],
    clones: &HashMap<String, PathBuf>,
    repos: &[Repo],
    chosen: Option<&Path>,
    now: i64,
) -> Vec<Group<Goal>> {
    let paths: Vec<String> = folders.iter().map(|it| end_of(&short(it), 48)).collect();
    let most = match query.trim().is_empty() {
        true => RECENT,
        false => picker::MOST,
    };
    let hits = fuzzy::search(query, paths.iter().map(|path| &**path), most);
    let score = hits.first().map_or(0, |hit| hit.score);
    let rows = hits.into_iter().map(|hit| {
        // It is found by all of its path, and told by the end of that.
        let (folder, path) = (&folders[hit.at], &paths[hit.at]);
        let (_, (name, letters)) = picker::parted(path, &hit.letters);
        Row {
            goal: Goal::Folder(Some(folder.clone())),
            icon: None,
            name,
            letters,
            note: path.clone().into(),
            checked: chosen == Some(&**folder),
            acts: false,
        }
    });
    let here = Group {
        label: Some((settings::here_icon(), "On this Mac")),
        rows: rows.collect(),
        score,
    };
    let at = |repo: &Repo| clones.get(&git::key(&picker::address(repo)));
    let listed = picker::repo_group(
        query,
        repos,
        now,
        |repo| Goal::Repo(picker::address(repo)),
        |repo| at(repo).map(|folder| end_of(&short(folder), 48)),
        "",
    );
    let none = fuzzy::search(query, [NO_FOLDER], 1).into_iter();
    let none = none.map(|hit| Row {
        goal: Goal::Folder(None),
        icon: Some(folder_icon(None)),
        name: NO_FOLDER.into(),
        letters: hit.letters,
        note: "Works in an empty folder of its own".into(),
        checked: chosen.is_none(),
        acts: false,
    });
    let none = Group {
        label: None,
        rows: none.collect(),
        score: 0,
    };
    let mut groups = vec![here, listed];
    groups.sort_by_key(|group| std::cmp::Reverse(group.score));
    groups.extend(picker::spelled(query, repos, "Clone", Goal::Repo));
    // Return chooses the first: what was looked for, if anything was.
    match query.trim().is_empty() {
        true => groups.insert(0, none),
        false => groups.push(none),
    }
    groups.push(Group {
        label: None,
        rows: vec![Row {
            goal: Goal::Other,
            icon: Some(Icon::new(IconName::FolderOpen)),
            name: match folders.is_empty() {
                true => "Choose a folder…".into(),
                false => "Choose another folder…".into(),
            },
            letters: Vec::new(),
            note: SharedString::default(),
            checked: false,
            acts: true,
        }],
        score: 0,
    });
    groups
}

/// Work to wait for, under the message box, and a way to give it up.
pub fn under_way(
    id: &'static str,
    words: String,
    stop: impl Fn(&ClickEvent, &mut Window, &mut gpui_kit::App) + 'static,
    cx: &gpui_kit::App,
) -> AnyElement {
    h_flex()
        .id(id)
        .h(px(24.))
        .px_2()
        .gap_2()
        .text_sm()
        .text_color(cx.theme().muted_foreground)
        .child(Spinner::new().xsmall())
        .child(words)
        .child(
            Button::new("give-up")
                .ghost()
                .xsmall()
                .label("Cancel")
                .on_click(stop),
        )
        .into_any_element()
}

impl App {
    /// The folders runs here have worked in, the last used first.
    fn used_folders(&self) -> Vec<PathBuf> {
        let mut folders: Vec<PathBuf> = Vec::new();
        let used = self.list.iter().filter_map(|run| run.folder.as_ref());
        for folder in self.folder.iter().chain(used) {
            if !folders.contains(folder) {
                folders.push(folder.clone());
            }
        }
        folders
    }

    /// The folder for the next run here, and the list to choose another from.
    pub(crate) fn render_folder(&self, cx: &mut Context<Self>) -> AnyElement {
        if let Some(cloning) = &self.folders.cloning {
            let words = match cloning.arrived {
                0 => format!("Cloning {}…", cloning.name),
                100 => format!("Cloning {}, almost done…", cloning.name),
                part => format!("Cloning {}, {part}%…", cloning.name),
            };
            let stop = cx.listener(|this, _, _, cx| {
                this.folders.cloning = None;
                cx.notify();
            });
            return under_way("cloning", words, stop, cx);
        }
        let label: SharedString = match &self.folder {
            Some(folder) => folder_name(folder).into(),
            None => NO_FOLDER.into(),
        };
        // Someone new is told that there is something to choose.
        let new = self.folder.is_none() && self.list.is_empty();
        let full = self.folder.as_deref().map(short);
        let query = self.folders.list.read(cx).query(cx);
        let repos = self.repos.read(cx);
        let mut groups = choices(
            &query,
            &self.used_folders(),
            &self.folders.clones,
            &repos.list,
            self.folder.as_deref(),
            now(),
        );
        if repos.token == Some(false) {
            groups.push(token_group(Goal::Token));
        }
        let picker = Picker {
            id: "folders",
            button: quiet("folder", folder_icon(self.folder.as_deref()), cx)
                .label(match new {
                    true => "Choose a folder".into(),
                    false => label.clone(),
                })
                .when(new, |this| this.text_color(cx.theme().foreground))
                .accessibility_label(format!("Folder: {label}"))
                .tooltip(full.unwrap_or_else(|| "It works in an empty folder of its own".into())),
            list: self.folders.list.clone(),
            open: self.folders.open,
            placeholder: "Find a folder or a repository, or paste an address",
            empty: "Nothing matches".into(),
            groups,
            foot: repos_foot(&self.repos, cx),
        };
        let (this, typed, picked) = (cx.weak_entity(), cx.weak_entity(), cx.weak_entity());
        picker
            .render(
                move |open, window, cx| {
                    this.update(cx, |this, cx| this.open_folders(open, window, cx))
                        .ok();
                },
                move |cx| drop(typed.update(cx, |_, cx| cx.notify())),
                move |goal, window, cx| {
                    picked
                        .update(cx, |this, cx| this.choose_goal(goal, window, cx))
                        .ok();
                },
                cx,
            )
            .into_any_element()
    }

    fn open_folders(&mut self, open: bool, window: &mut Window, cx: &mut Context<Self>) {
        if open == self.folders.open {
            return;
        }
        self.folders.open = open;
        if !open {
            self.focus_again(window, cx);
            return;
        }
        self.folders
            .list
            .update(cx, |list, cx| list.set_query("", window, cx));
        self.repos.update(cx, |repos, cx| repos.refresh(cx));
        // See which of the repositories are here already.
        let mut folders = self.used_folders();
        folders.truncate(LOOKED_AT);
        let home = self.home.clone();
        let looked = tokio::spawn(async move {
            let mut clones = HashMap::new();
            for folder in folders {
                if let Some(repo) = git::remote(&folder, &home).await {
                    // The last used of several clones.
                    clones.entry(git::key(&repo)).or_insert(folder);
                }
            }
            clones
        });
        self.folders._looking = cx.spawn(async move |this, cx| {
            let Ok(clones) = looked.await else { return };
            this.update(cx, |this, cx| {
                this.folders.clones = clones;
                cx.notify();
            })
            .ok();
        });
        cx.notify();
    }

    fn choose_goal(&mut self, goal: Goal, window: &mut Window, cx: &mut Context<Self>) {
        self.folders.open = false;
        self.focus_again(window, cx);
        match goal {
            Goal::Folder(folder) => self.use_folder(folder, cx),
            Goal::Other => self.choose_folder(window, cx),
            Goal::Token => self.ask_for_token(window, cx),
            Goal::Repo(repo) => match self.folders.clones.get(&git::key(&repo)) {
                Some(folder) => self.use_folder(Some(folder.clone()), cx),
                None => self.ask_where(repo, window, cx),
            },
        }
        cx.notify();
    }

    /// Have the next run here work in `folder`, as the user chose. That is in
    /// whatever project the folder belongs to.
    pub(crate) fn use_folder(&mut self, folder: Option<PathBuf>, cx: &mut Context<Self>) {
        if folder.is_some() {
            self.for_project = None;
        }
        self.set_folder(folder, cx);
    }

    /// Ask which folder to clone `repo` into.
    fn ask_where(&mut self, repo: String, window: &mut Window, cx: &mut Context<Self>) {
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Clone Here".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(chosen) = chosen.await else { return };
            this.update(cx, |this, cx| {
                if let Some(Some(folder)) = this.done(chosen, cx)
                    && let Some(parent) = folder.into_iter().next()
                {
                    this.clone_into(repo, parent, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    /// Clone `repo` into `parent`, for the next run here.
    fn clone_into(&mut self, repo: String, parent: PathBuf, cx: &mut Context<Self>) {
        let name: SharedString = git::name(&repo).to_owned().into();
        let (cloud, home) = (self.runs.cloud().clone(), self.home.clone());
        let (sender, mut arrived) = tokio::sync::watch::channel(0);
        let work = tokio::spawn(async move {
            // Without it, the user's own sign-in for Git may do.
            let github = cloud.borrow_github().await.ok().flatten();
            let tell = move |part| {
                sender.send_replace(part);
            };
            git::clone(&repo, github.as_ref(), &parent, &home, tell).await
        });
        let stop = Abort(work.abort_handle());
        let work = cx.spawn(async move |this, cx| {
            let _stop = stop;
            while arrived.changed().await.is_ok() {
                let part = *arrived.borrow_and_update();
                this.update(cx, |this, cx| {
                    if let Some(cloning) = &mut this.folders.cloning {
                        cloning.arrived = part;
                    }
                    cx.notify();
                })
                .ok();
            }
            let made = work.await.map_err(anyhow::Error::from).flatten();
            this.update(cx, |this, cx| {
                let wanted = this.folders.cloning.take().is_some_and(|it| it.wanted);
                if let Some(folder) = this.done(made, cx).filter(|_| wanted) {
                    this.set_folder(Some(folder), cx);
                }
                cx.notify();
            })
            .ok();
        });
        self.error = None;
        self.for_project = None;
        self.folders.cloning = Some(Cloning {
            name,
            arrived: 0,
            wanted: true,
            _work: work,
        });
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::{Goal, Group, choices};
    use crate::git;
    use runner_core::github::Repo;
    use std::collections::HashMap;
    use std::path::PathBuf;

    fn goals(groups: &[Group<Goal>]) -> Vec<Goal> {
        let rows = groups.iter().flat_map(|group| &group.rows);
        rows.map(|row| row.goal.clone()).collect()
    }

    #[test]
    fn folders_and_repositories_are_found_together() {
        let repo = |name: &str| Repo {
            name: name.into(),
            private: false,
            default_branch: "main".into(),
            pushed_at: None,
        };
        let repos = [repo("acme/web"), repo("acme/gratefulagents")];
        let folders: Vec<PathBuf> = (0..9)
            .map(|at| format!("/code/folder-{at}").into())
            .chain(["/code/almanac".into()])
            .collect();
        let web = "https://github.com/acme/web.git";
        let clones = HashMap::from([(git::key(web), folders[9].clone())]);
        let find = |query: &str| choices(query, &folders, &clones, &repos, None, 0);

        // Nothing typed: none, the last used, the repositories, then any other.
        let all = find("");
        assert_eq!(goals(&all[..1]), [Goal::Folder(None)]);
        assert_eq!(all[1].rows.len(), super::RECENT);
        assert_eq!(all[2].rows.len(), 2);
        assert_eq!(all[2].rows[0].note, "/code/almanac");
        assert_eq!(goals(&all).last(), Some(&Goal::Other));

        let address = |name: &str| Goal::Repo(format!("https://github.com/{name}"));
        assert_eq!(
            goals(&find("gratagents")),
            [address("acme/gratefulagents"), Goal::Other]
        );
        // One not listed while nothing was typed.
        let almanac = Goal::Folder(Some(folders[9].clone()));
        assert_eq!(goals(&find("almanac")), [almanac, Goal::Other]);
        // None is found by its name, but never before what else is.
        assert_eq!(goals(&find("no f")), [Goal::Folder(None), Goal::Other]);
        let all = goals(&find("old"));
        assert!(matches!(all[0], Goal::Folder(Some(_))), "{all:?}");
        assert!(all.ends_with(&[Goal::Folder(None), Goal::Other]), "{all:?}");
        // The better fit comes first, whichever kind it is.
        assert_eq!(goals(&find("web"))[0], address("acme/web"));
        // One that is not listed at all can be spelled out.
        assert_eq!(
            goals(&find("octocat/hello")),
            [address("octocat/hello"), Goal::Other]
        );
        assert_eq!(goals(&find("Acme/Web"))[0], address("acme/web"));
        assert_eq!(goals(&find("Acme/Web")).len(), 2);
    }
}
