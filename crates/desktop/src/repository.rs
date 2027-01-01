//! The repository and branch a new run in the cloud starts from, chosen from
//! those the user's GitHub token lists, or given by address. The folder
//! chosen for runs here offers its own, if the cloud can use them, and says
//! what it has that the cloud cannot see.

use std::path::PathBuf;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::command::CommandState;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::*;
use runner_core::github::Repo;

use crate::app::Abort;
use crate::cloud::Cloud;
use crate::fuzzy;
use crate::git::{self, Branches, Origin};
use crate::github::Repos;
use crate::picker::{self, Foot, Group, Picker, Row};
use crate::sidebar::now;
use crate::theme;

pub struct Repository {
    home: PathBuf,
    cloud: Cloud,
    repos: Entity<Repos>,
    repo: String,
    branch: String,
    /// The branches of the repository, as last read.
    branches: Option<Result<Branches, SharedString>>,
    reading: Option<Task<()>>,
    open: Option<List>,
    repo_list: Entity<CommandState>,
    branch_list: Entity<CommandState>,
    /// The folder last asked about, and what it offers.
    folder: Option<PathBuf>,
    offered: Option<Origin>,
    _checking: Task<()>,
    _subscription: Subscription,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum List {
    Repos,
    Branches,
}

/// What the owner is to do.
pub enum Event {
    /// Something was chosen, or not, so the user goes on writing.
    Chosen,
    /// The user wants to give a GitHub token.
    Token,
}

impl EventEmitter<Event> for Repository {}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Goal {
    /// A repository's address, and its own branch if that is known.
    Repo(String, Option<String>),
    Token,
}

impl Repository {
    pub fn new(
        home: PathBuf,
        cloud: Cloud,
        repos: Entity<Repos>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let subscription = cx.observe(&repos, |_, _, cx| cx.notify());
        Self {
            home,
            cloud,
            repos,
            repo: String::new(),
            branch: String::new(),
            branches: None,
            reading: None,
            open: None,
            repo_list: cx.new(|cx| CommandState::new(window, cx)),
            branch_list: cx.new(|cx| CommandState::new(window, cx)),
            folder: None,
            offered: None,
            _checking: Task::ready(()),
            _subscription: subscription,
        }
    }

    /// The repository and branch chosen.
    pub fn value(&self) -> (String, String) {
        (self.repo.clone(), self.branch.clone())
    }

    /// The project already knows the branch. Only look up alternatives if
    /// the user opens the picker, and don't let a pending folder replace it.
    pub(crate) fn use_project(&mut self, repo: String, branch: String, cx: &mut Context<Self>) {
        self._checking = Task::ready(());
        self.offered = None;
        self.reading = None;
        self.branches = None;
        self.open = None;
        self.repo = repo;
        self.branch = branch;
        cx.notify();
    }

    /// Offer what `folder` has, unless something else was chosen.
    pub fn offer_from(&mut self, folder: Option<PathBuf>, cx: &mut Context<Self>) {
        if folder == self.folder {
            return;
        }
        self.folder = folder.clone();
        let Some(folder) = folder else { return };
        let home = self.home.clone();
        let found = tokio::spawn(async move { git::origin(&folder, &home).await });
        self._checking = cx.spawn(async move |this, cx| {
            let Ok(offered) = found.await else { return };
            this.update(cx, |this, cx| this.offered(offered, cx)).ok();
        });
    }

    fn offered(&mut self, offered: Option<Origin>, cx: &mut Context<Self>) {
        let before = self.offered.as_ref();
        let untouched = self.repo.is_empty() || before.is_some_and(|before| self.is(before));
        if untouched {
            let (repo, branch) = offered
                .as_ref()
                .map(|offered| (offered.repo.clone(), offered.branch.clone()))
                .unwrap_or_default();
            self.choose(repo, Some(branch), cx);
        }
        self.offered = offered;
        cx.notify();
    }

    fn is(&self, origin: &Origin) -> bool {
        self.repo == origin.repo && self.branch == origin.branch
    }

    /// Start from `repo`, on `branch` or the one it is on by itself.
    fn choose(&mut self, repo: String, branch: Option<String>, cx: &mut Context<Self>) {
        self.repo = repo;
        self.branch = branch.unwrap_or_default();
        self.branches = None;
        self.read_branches(cx);
    }

    fn read_branches(&mut self, cx: &mut Context<Self>) {
        self.reading = None;
        cx.notify();
        if self.repo.is_empty() {
            return;
        }
        let (repo, cloud) = (self.repo.clone(), self.cloud.clone());
        let work = tokio::spawn(async move {
            // Without it, a public repository still answers.
            let github = cloud.borrow_github().await.ok().flatten();
            git::branches(&repo, github.as_ref()).await
        });
        let stop = Abort(work.abort_handle());
        self.reading = Some(cx.spawn(async move |this, cx| {
            let _stop = stop;
            let read = work.await.map_err(anyhow::Error::from).flatten();
            this.update(cx, |this, cx| {
                this.reading = None;
                if let Ok(branches) = &read
                    && this.branch.is_empty()
                {
                    this.branch = branches.default.clone();
                }
                this.branches = Some(read.map_err(|error| format!("{error:#}").into()));
                cx.notify();
            })
            .ok();
        }));
    }

    fn opened(&mut self, list: List, open: bool, window: &mut Window, cx: &mut Context<Self>) {
        if open == (self.open == Some(list)) {
            return;
        }
        self.open = open.then_some(list);
        if !open {
            cx.emit(Event::Chosen);
            cx.notify();
            return;
        }
        let state = match list {
            List::Repos => &self.repo_list,
            List::Branches => &self.branch_list,
        };
        state.update(cx, |state, cx| state.set_query("", window, cx));
        match list {
            List::Repos => self.repos.update(cx, |repos, cx| repos.refresh(cx)),
            // One may have been pushed since.
            List::Branches if self.reading.is_none() => self.read_branches(cx),
            List::Branches => {}
        }
        cx.notify();
    }

    fn render_repos(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let chosen = !self.repo.is_empty();
        let name = match chosen {
            true => git::name(&self.repo).to_owned(),
            false => "Choose a repository".into(),
        };
        let query = self.repo_list.read(cx).query(cx);
        let repos = self.repos.read(cx);
        let mut groups = repo_choices(&query, &repos.list, &self.repo, now());
        if repos.token == Some(false) {
            groups.push(token_group(Goal::Token));
        }
        let private = repos
            .list
            .iter()
            .any(|repo| repo.private && git::key(&picker::address(repo)) == git::key(&self.repo));
        let button = quiet("repository", picker::repo_icon(private), cx)
            .label(name.clone())
            .accessibility_label(format!("Repository: {name}"));
        let picker = Picker {
            id: "repositories",
            button,
            list: self.repo_list.clone(),
            open: self.open == Some(List::Repos),
            placeholder: "Find a repository, or paste its address",
            empty: match query.trim().is_empty() {
                true => "Type owner/name, or paste an address".into(),
                false => "No repository matches".into(),
            },
            groups,
            foot: repos_foot(&self.repos, cx),
        };
        let (this, typed, picked) = (cx.weak_entity(), cx.weak_entity(), cx.weak_entity());
        picker.render(
            move |open, window, cx| {
                let opened = |this: &mut Self, cx: &mut Context<Self>| {
                    this.opened(List::Repos, open, window, cx);
                };
                this.update(cx, opened).ok();
            },
            move |cx| drop(typed.update(cx, |_, cx| cx.notify())),
            move |goal, _, cx| {
                picked
                    .update(cx, |this, cx| {
                        this.open = None;
                        match goal {
                            Goal::Repo(repo, branch) => {
                                this.choose(repo, branch, cx);
                                cx.emit(Event::Chosen);
                            }
                            Goal::Token => cx.emit(Event::Token),
                        }
                        cx.notify();
                    })
                    .ok();
            },
            cx,
        )
    }

    fn render_branches(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let name = match self.branch.is_empty() {
            true => "Branch".to_owned(),
            false => self.branch.clone(),
        };
        let query = self.branch_list.read(cx).query(cx);
        let known = self.branches.as_ref().and_then(|read| read.as_ref().ok());
        let icon = Icon::new(gpui_kit::assets::IconName::GitBranch);
        let button = quiet("branch", icon, cx)
            .label(name.clone())
            .accessibility_label(format!("Branch: {name}"));
        let picker = Picker {
            id: "branches",
            button,
            list: self.branch_list.clone(),
            open: self.open == Some(List::Branches),
            placeholder: "Find a branch",
            empty: match known {
                Some(_) => "No branch matches".into(),
                None if self.reading.is_some() => "Reading the branches…".into(),
                None => "Type the name of a branch".into(),
            },
            groups: branch_choices(&query, known, &self.branch),
            foot: None,
        };
        let (this, typed, picked) = (cx.weak_entity(), cx.weak_entity(), cx.weak_entity());
        picker.render(
            move |open, window, cx| {
                let opened = |this: &mut Self, cx: &mut Context<Self>| {
                    this.opened(List::Branches, open, window, cx);
                };
                this.update(cx, opened).ok();
            },
            move |cx| drop(typed.update(cx, |_, cx| cx.notify())),
            move |branch: String, _, cx| {
                picked
                    .update(cx, |this, cx| {
                        this.open = None;
                        this.branch = branch;
                        cx.emit(Event::Chosen);
                        cx.notify();
                    })
                    .ok();
            },
            cx,
        )
    }

    /// What is wrong with the repository or the branch, as far as is known.
    fn problem(&self) -> Option<SharedString> {
        // Said only of what the folder offered, as it offered it.
        let offered = self.offered.as_ref().filter(|offered| self.is(offered));
        if let Some(unseen) = offered.and_then(|offered| offered.unseen.clone()) {
            return Some(unseen.into());
        }
        match self.branches.as_ref()? {
            Err(problem) => Some(problem.clone()),
            Ok(branches) if !branches.all.contains(&self.branch) => Some(
                format!(
                    "{} has no branch named {}.",
                    git::name(&self.repo),
                    self.branch
                )
                .into(),
            ),
            Ok(_) => None,
        }
    }
}

/// A button under the message box that opens a list.
pub fn quiet(id: &'static str, icon: Icon, cx: &App) -> Button {
    Button::new(id)
        .ghost()
        .small()
        .icon(icon)
        .text_color(cx.theme().muted_foreground)
        .dropdown_caret(true)
}

fn repo_choices(query: &str, repos: &[Repo], chosen: &str, now: i64) -> Vec<Group<Goal>> {
    let own = |repo: &Repo| Goal::Repo(picker::address(repo), Some(repo.default_branch.clone()));
    let listed = picker::repo_group(query, repos, now, own, |_| None, chosen);
    let spelled = picker::spelled(query, repos, "Use", |repo| Goal::Repo(repo, None));
    [listed].into_iter().chain(spelled).collect()
}

/// The way to a GitHub token, where there is none.
pub fn token_group<T>(goal: T) -> Group<T> {
    Group {
        label: None,
        rows: vec![Row {
            goal,
            icon: Some(Icon::new(IconName::Plus)),
            name: "Add a GitHub token to see your repositories…".into(),
            letters: Vec::new(),
            note: SharedString::default(),
            checked: false,
            acts: true,
        }],
        score: 0,
    }
}

/// How the list of repositories is doing, if that is worth a word.
pub fn repos_foot(repos: &Entity<Repos>, cx: &App) -> Option<Foot> {
    let now = repos.read(cx);
    let words: SharedString = if let Some(problem) = &now.problem {
        problem.clone()
    } else if now.is_reading() && now.list.is_empty() {
        "Reading your repositories…".into()
    } else if now.cut {
        let many = now.list.len();
        format!("Only the {many} pushed to last are listed. Type owner/name for another.").into()
    } else {
        return None;
    };
    let again = now.problem.is_some().then(|| repos.downgrade());
    Some(std::rc::Rc::new(move |_, cx| {
        let button = again.clone().map(|repos| {
            Button::new("again")
                .small()
                .outline()
                .label("Try again")
                .on_click(move |_, _, cx| {
                    repos.update(cx, |repos, cx| repos.read_again(cx)).ok();
                })
        });
        h_flex()
            .w_full()
            .gap_2()
            .px_3()
            .py_2()
            .border_t_1()
            .border_color(cx.theme().border)
            .child(
                theme::note(cx)
                    .flex_1()
                    .min_w_0()
                    .whitespace_normal()
                    .child(words.clone()),
            )
            .children(button)
            .into_any_element()
    }))
}

fn branch_choices(query: &str, known: Option<&Branches>, chosen: &str) -> Vec<Group<String>> {
    let row = |branch: &str, name: String| Row {
        goal: branch.to_owned(),
        icon: None,
        name: name.into(),
        letters: Vec::new(),
        note: SharedString::default(),
        checked: branch == chosen,
        acts: false,
    };
    let group = |rows| Group {
        label: None,
        rows,
        score: 0,
    };
    let Some(branches) = known else {
        // Nobody knows which there are, so the user says.
        let typed = query.trim();
        let rows = (!typed.is_empty()).then(|| row(typed, format!("Use {typed}")));
        return vec![group(rows.into_iter().collect())];
    };
    let hits = fuzzy::search(query, branches.all.iter().map(|it| &**it), picker::MOST);
    let rows = hits.into_iter().map(|hit| {
        let branch = &branches.all[hit.at];
        Row {
            letters: hit.letters,
            note: match *branch == branches.default {
                true => "default".into(),
                false => SharedString::default(),
            },
            ..row(branch, branch.clone())
        }
    });
    vec![group(rows.collect())]
}

impl Render for Repository {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let color = cx.theme().warning;
        let problem = self.problem().map(|problem| {
            let sign = Icon::new(IconName::TriangleAlert);
            // Its sign is right under the repository's.
            div().px_2().child(theme::notice(sign, color, problem, cx))
        });
        let branches = (!self.repo.is_empty()).then(|| self.render_branches(cx));
        v_flex()
            .w_full()
            .gap_1()
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .gap_1()
                    .child(self.render_repos(cx))
                    .children(branches),
            )
            .children(problem)
    }
}

#[cfg(test)]
mod tests {
    use super::{Goal, branch_choices, repo_choices};
    use crate::git::Branches;
    use runner_core::github::Repo;

    #[test]
    fn a_repository_comes_with_its_own_branch() {
        let repos = [Repo {
            name: "acme/web".into(),
            private: true,
            default_branch: "trunk".into(),
            pushed_at: Some("2026-12-16T10:00:00Z".parse().unwrap()),
        }];
        let now = repos[0].pushed_at.unwrap().as_millisecond() + 3 * 3_600_000;
        let found = repo_choices("wb", &repos, "https://github.com/acme/web.git", now);
        let row = &found[0].rows[0];
        let web = "https://github.com/acme/web".to_owned();
        assert_eq!(row.goal, Goal::Repo(web, Some("trunk".into())));
        assert!(row.checked);
        assert_eq!(row.note, "Pushed 3h ago");
        // Any other by its address, whose branch is asked for then.
        let found = repo_choices("https://gitlab.com/a/b", &repos, "", now);
        let other = "https://gitlab.com/a/b".to_owned();
        assert_eq!(found[1].rows[0].goal, Goal::Repo(other, None));
        assert_eq!(found[1].rows[0].name, "Use gitlab.com/a/b");
    }

    #[test]
    fn a_branch_is_chosen_from_those_there_are_if_they_are_known() {
        let known = Branches {
            default: "main".into(),
            all: vec!["main".into(), "fix/leap-year".into()],
        };
        let names = |query: &str, known: Option<&Branches>| -> Vec<String> {
            let rows = branch_choices(query, known, "main").remove(0).rows;
            rows.into_iter().map(|row| row.goal).collect()
        };
        assert_eq!(names("", Some(&known)), ["main", "fix/leap-year"]);
        assert_eq!(names("leap", Some(&known)), ["fix/leap-year"]);
        assert!(names("nope", Some(&known)).is_empty());
        assert!(names("", None).is_empty());
        assert_eq!(names(" nope ", None), ["nope"]);
    }
}
