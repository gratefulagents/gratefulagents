//! Pointing the agent at files and folders with @, or skills with $. Only
//! `@path` or `$name` goes into the message: the agent reads what it needs
//! in its own copy, as it is then.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow};
use gpui_kit::assets::IconName as Extra;
use gpui_kit::component::input::{Enter, Escape, IndentInline, InlineToken, MoveDown, MoveUp};
use gpui_kit::component::{ActiveTheme as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use runner_core::github::{self, Api, GitHub};
use runner_core::skills::{self, Skill};
use service::{Service, Start};

use crate::app::{Abort, App, INSET};
use crate::fuzzy;
use crate::picker;
use crate::runs::{Listed, Place};
use crate::theme;

/// How many are shown at once: typing more finds the others.
const SHOWN: usize = 10;
/// How long a list is taken to be all there are, as files come and go.
const FRESH: Duration = Duration::from_secs(3);
/// The most that are listed, so that a huge folder stays quick.
const MOST: usize = 200_000;

/// Where the files to point at are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    Folder(PathBuf),
    /// A branch of the repository of a folder, as a copy that starts from it
    /// will have it.
    Branch(PathBuf, String),
    GitHub {
        repo: String,
        branch: String,
    },
}

/// The files and folders of a source, folders ending in a slash, the
/// shallowest first.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Files {
    pub paths: Vec<String>,
    /// Whether there were more than are listed.
    pub cut: bool,
}

/// The mention being typed and what it finds.
#[derive(Default)]
pub struct Mentions {
    /// What was listed last, from where, and when.
    listed: Option<(Source, Instant, Result<Arc<Files>, SharedString>)>,
    reading: Option<(Source, Task<()>)>,
    /// Read once per $, not on every letter.
    skills: Option<Vec<Skill>>,
    workspace: Option<PathBuf>,
    typed: Option<Typed>,
    found: Vec<Found>,
    selected: usize,
    searching: Option<Task<()>>,
    /// The mention the list was closed at, which it stays closed for.
    closed: Option<(Kind, usize)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    File,
    Skill,
}

/// An @ or $ and what follows it, up to where the typing is.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Typed {
    kind: Kind,
    at: usize,
    end: usize,
    query: String,
}

impl Typed {
    fn start(&self) -> (Kind, usize) {
        (self.kind, self.at)
    }
}

#[derive(Clone)]
struct Found {
    name: SharedString,
    letters: Vec<Range<usize>>,
    description: Option<SharedString>,
}

/// Only at the start of a word, not in an email address or a larger word.
fn typed(text: &str, cursor: usize) -> Option<Typed> {
    let before = text.get(..cursor)?;
    let start = |marker: char| {
        let at = before.rfind(marker)?;
        let previous = before[..at].chars().next_back();
        previous
            .is_none_or(|c| c.is_whitespace() || "([{\"'".contains(c))
            .then_some(at)
    };
    // A dollar can itself be part of a path, even after a space in a quote.
    if let Some(at) = start('@') {
        let after = &before[at + 1..];
        let query = match after.strip_prefix('"') {
            Some(quoted) => (!quoted.contains(['"', '\n'])).then_some(quoted),
            None => (!after.contains(char::is_whitespace)).then_some(after),
        };
        if let Some(query) = query {
            return Some(Typed {
                kind: Kind::File,
                at,
                end: cursor,
                query: query.into(),
            });
        }
    }
    let at = start('$')?;
    let query = &before[at + 1..];
    if !query.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return None;
    }
    Some(Typed {
        kind: Kind::Skill,
        at,
        end: cursor,
        query: query.into(),
    })
}

/// How `path` is written in a message.
pub fn mention(path: &str) -> String {
    match path.contains(char::is_whitespace) {
        true => format!("@\"{path}\""),
        false => format!("@{path}"),
    }
}

fn chat_skills(service: &Service, workspace: Option<&Path>) -> Vec<Skill> {
    let mut all = service.skills();
    if let Some(workspace) = workspace {
        all.extend(skills::find(&skills::project_dir(workspace)));
        // Both would insert the same $name.
        all.sort_by(|a, b| a.name.cmp(&b.name));
        all.dedup_by(|a, b| a.name == b.name);
    }
    all
}

fn skill_token(name: &str) -> InlineToken {
    let text = SharedString::from(format!("${name}"));
    InlineToken::new(text.clone(), text)
}

impl Mentions {
    pub(crate) fn clear(&mut self) {
        self.typed = None;
        self.closed = None;
        self.searching = None;
        self.skills = None;
        self.workspace = None;
        self.selected = 0;
        self.found.clear();
    }

    fn find_skills(&mut self) {
        let (Some(typed), Some(skills)) = (&self.typed, &self.skills) else {
            return;
        };
        if typed.kind != Kind::Skill {
            return;
        }
        let names = skills.iter().map(|skill| skill.name.as_str());
        let hits = fuzzy::search(&typed.query, names, SHOWN);
        self.selected = self.selected.min(hits.len().saturating_sub(1));
        self.found = hits
            .into_iter()
            .map(|hit| {
                let skill = &skills[hit.at];
                Found {
                    name: skill.name.clone().into(),
                    letters: hit.letters,
                    description: Some(skill.description.clone().into()),
                }
            })
            .collect();
    }
}

/// What `source` has, which can take a while. `github` reads a repository
/// there, else only a public one can be.
pub async fn list(source: Source, github: Option<GitHub>) -> Result<Files> {
    let mut files = match source {
        Source::Folder(folder) => tokio::task::spawn_blocking(move || walk(&folder)).await?,
        Source::Branch(folder, branch) => branch_files(&folder, &branch).await?,
        Source::GitHub { repo, branch } => {
            let name =
                on_github(&repo).context("Files can be listed only for repositories on GitHub.")?;
            let token = github.map(|github| github.token).unwrap_or_default();
            let files = Api::new(github::API)?.files(&token, &name, &branch).await?;
            Files {
                paths: files.paths,
                cut: files.cut,
            }
        }
    };
    files
        .paths
        .sort_by(|a, b| (depth(a), a.as_str()).cmp(&(depth(b), b.as_str())));
    Ok(files)
}

fn depth(path: &str) -> usize {
    path.trim_end_matches('/').matches('/').count()
}

/// The files of `folder`, without what Git ignores, in a repository or not.
fn walk(folder: &Path) -> Files {
    let walk = ignore::WalkBuilder::new(folder)
        .hidden(false)
        .require_git(false)
        .filter_entry(|entry| entry.file_name() != ".git")
        .build();
    let mut files = Files::default();
    for entry in walk.flatten() {
        let Ok(path) = entry.path().strip_prefix(folder) else {
            continue;
        };
        if path.as_os_str().is_empty() {
            continue;
        }
        if files.paths.len() == MOST {
            files.cut = true;
            break;
        }
        let mut path = path.to_string_lossy().into_owned();
        if entry.file_type().is_some_and(|kind| kind.is_dir()) {
            path.push('/');
        }
        files.paths.push(path);
    }
    files
}

/// The files of `folder` on `branch`, as Git has them.
async fn branch_files(folder: &Path, branch: &str) -> Result<Files> {
    let listed = tokio::process::Command::new("git")
        .args(["ls-tree", "-r", "-t", "-z", "--end-of-options", branch])
        .current_dir(folder)
        .output()
        .await
        .context("could not run git")?;
    if !listed.status.success() {
        return Err(anyhow!("Git could not list the branch {branch}."));
    }
    let listed = String::from_utf8_lossy(&listed.stdout);
    let paths = listed.split('\0').filter_map(|line| {
        let (about, path) = line.split_once('\t')?;
        match about.split(' ').nth(1)? {
            "blob" => Some(path.to_owned()),
            "tree" => Some(format!("{path}/")),
            _ => None,
        }
    });
    Ok(Files {
        paths: paths.take(MOST).collect(),
        cut: false,
    })
}

/// The owner and name of a repository on GitHub, from its address.
fn on_github(repo: &str) -> Option<String> {
    let rest = repo.strip_prefix(github::SITE)?.strip_prefix('/')?;
    let rest = rest.trim_end_matches('/');
    let name = rest.strip_suffix(".git").unwrap_or(rest);
    let parts: Vec<&str> = name.split('/').collect();
    let plain = |part: &str| {
        !part.is_empty()
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
    };
    (parts.len() == 2 && parts.iter().all(|part| plain(part))).then(|| name.to_owned())
}

impl App {
    /// Where the files are that the message being written can point at.
    fn file_source(&self, cx: &gpui_kit::App) -> Option<Source> {
        match self.shown_run(cx) {
            Some(run) if run.coordinator => self.project_files(run),
            Some(run) if run.id.place == Place::Here => run.workspace.clone().map(Source::Folder),
            Some(run) => {
                let runs = self.runs.cloud().runs();
                let runs = runs.borrow();
                let run = runs.iter().find(|listed| listed.id == run.id.id)?;
                Some(Source::GitHub {
                    repo: run.repo.clone(),
                    branch: run.branch.clone(),
                })
            }
            None if self.shown.is_some() => None,
            None if self.place == Place::Cloud => {
                let (repo, branch) = self.repository.read(cx).value();
                let chosen = !repo.is_empty() && !branch.is_empty();
                chosen.then_some(Source::GitHub { repo, branch })
            }
            None => {
                let folder = self.folder.clone()?;
                Some(match self.copies.chosen() {
                    Some(Start::Branch(branch)) => Source::Branch(folder, branch.clone()),
                    _ => Source::Folder(folder),
                })
            }
        }
    }

    /// Those the conversation of a project can point its runs at. It has none
    /// of its own, and of several folders nobody could tell which is meant.
    fn project_files(&self, run: &Listed) -> Option<Source> {
        let [only] = &self.projects.for_run(run)?.workspaces[..] else {
            return None;
        };
        Some(match run.id.place {
            Place::Here => Source::Folder(PathBuf::from(&only.location)),
            Place::Cloud => Source::GitHub {
                repo: only.location.clone(),
                branch: only.branch.clone(),
            },
        })
    }

    /// A cloud repository or a branch not yet checked out has no local
    /// skills directory, and a run without a folder has none to look in. Never
    /// substitute the folder of a different chat.
    pub(crate) fn skill_workspace(&self, cx: &gpui_kit::App) -> Option<PathBuf> {
        if self
            .shown_run(cx)
            .is_some_and(|run| run.plain && !run.coordinator)
        {
            return None;
        }
        match self.file_source(cx) {
            Some(Source::Folder(folder)) => Some(folder),
            _ => None,
        }
    }

    /// See whether a mention is being typed, now that the message has changed.
    pub(crate) fn mention_typed(&mut self, cx: &mut Context<Self>) {
        let composer = self.composer.read(cx);
        let typed = typed(&composer.value(), composer.cursor());
        let Some(typed) = typed.filter(|typed| {
            !composer
                .tokens()
                .iter()
                .any(|token| token.range().contains(&typed.at))
        }) else {
            self.mentions.clear();
            return;
        };
        let workspace = match typed.kind {
            Kind::File => None,
            Kind::Skill => self.skill_workspace(cx),
        };
        let mentions = &mut self.mentions;
        if mentions.closed == Some(typed.start()) {
            return;
        }
        let new = mentions.typed.as_ref().map(Typed::start) != Some(typed.start())
            || mentions.workspace != workspace;
        if new {
            mentions.clear();
            mentions.workspace = workspace;
        } else if mentions.typed.as_ref() == Some(&typed) {
            return;
        }
        let kind = typed.kind;
        mentions.typed = Some(typed);
        // What fits best now is what Return takes.
        mentions.selected = 0;
        match kind {
            Kind::File => {
                self.read_files(cx);
                self.find_files(cx);
            }
            Kind::Skill if new => self.read_skills(cx),
            Kind::Skill => mentions.find_skills(),
        }
    }

    fn read_skills(&mut self, cx: &mut Context<Self>) {
        let service = self.runs.service().clone();
        let workspace = self.mentions.workspace.clone();
        let skills =
            cx.background_spawn(async move { chat_skills(&service, workspace.as_deref()) });
        self.mentions.searching = Some(cx.spawn(async move |this, cx| {
            let skills = skills.await;
            this.update(cx, |this, cx| {
                this.mentions.skills = Some(skills);
                this.mentions.find_skills();
                cx.notify();
            })
            .ok();
        }));
    }

    /// List the files to point at, unless that was just done.
    fn read_files(&mut self, cx: &mut Context<Self>) {
        let Some(source) = self.file_source(cx) else {
            self.mentions.listed = None;
            return;
        };
        let mentions = &self.mentions;
        let fresh =
            matches!(&mentions.listed, Some((of, at, _)) if *of == source && at.elapsed() < FRESH);
        let reading = matches!(&mentions.reading, Some((of, _)) if *of == source);
        if fresh || reading {
            return;
        }
        let cloud = self.runs.cloud().clone();
        let read = source.clone();
        let work = tokio::spawn(async move {
            let github = match read {
                Source::GitHub { .. } => cloud.borrow_github().await.ok().flatten(),
                _ => None,
            };
            list(read, github).await
        });
        let stop = Abort(work.abort_handle());
        let of = source.clone();
        let task = cx.spawn(async move |this, cx| {
            let _stop = stop;
            let read = work.await.map_err(anyhow::Error::from).flatten();
            this.update(cx, |this, cx| {
                let read = read
                    .map(Arc::new)
                    .map_err(|error| format!("{error:#}").into());
                this.mentions.listed = Some((of, Instant::now(), read));
                this.mentions.reading = None;
                this.find_files(cx);
                cx.notify();
            })
            .ok();
        });
        self.mentions.reading = Some((source, task));
    }

    /// Find what is typed after the @, away from the window's thread: there
    /// can be very many files.
    fn find_files(&mut self, cx: &mut Context<Self>) {
        let mentions = &self.mentions;
        let (Some(typed), Some((_, _, Ok(files)))) = (&mentions.typed, &mentions.listed) else {
            return;
        };
        // A file listing can finish after the user has started a $ instead.
        if typed.kind != Kind::File {
            return;
        }
        let (query, files) = (typed.query.clone(), files.clone());
        let found = cx.background_spawn(async move {
            let paths = files.paths.iter().map(String::as_str);
            let hits = fuzzy::search(&query, paths, SHOWN);
            let found = hits.into_iter().map(|hit| Found {
                name: files.paths[hit.at].clone().into(),
                letters: hit.letters,
                description: None,
            });
            (query, found.collect::<Vec<_>>())
        });
        self.mentions.searching = Some(cx.spawn(async move |this, cx| {
            let (query, found) = found.await;
            this.update(cx, |this, cx| {
                let mentions = &mut this.mentions;
                if mentions
                    .typed
                    .as_ref()
                    .is_some_and(|typed| typed.kind == Kind::File && typed.query == query)
                {
                    mentions.selected = mentions.selected.min(found.len().saturating_sub(1));
                    mentions.found = found;
                    cx.notify();
                }
            })
            .ok();
        }));
    }

    /// The mention at the caret, if its list is open.
    fn active_mention(&self, cx: &gpui_kit::App) -> Option<&Typed> {
        let typed = self.mentions.typed.as_ref()?;
        if typed.kind == Kind::Skill && self.mentions.workspace != self.skill_workspace(cx) {
            return None;
        }
        (typed.end == self.composer.read(cx).cursor()).then_some(typed)
    }

    /// Replace just what was typed with one token, deleted whole.
    fn choose_mention(&mut self, at: usize, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(typed), Some(found)) = (self.active_mention(cx), self.mentions.found.get(at))
        else {
            return;
        };
        let token = match typed.kind {
            Kind::File => InlineToken::new(found.name.clone(), mention(&found.name)),
            Kind::Skill => skill_token(&found.name),
        };
        self.insert_mention(typed.at..typed.end, token, window, cx);
    }

    /// From Plugins there's no query to replace. Keep the rest of the draft.
    pub(crate) fn insert_skill(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        let at = self.composer.read(cx).cursor();
        self.insert_mention(at..at, skill_token(name), window, cx);
    }

    /// The keys that work in the list while it is open, before the message
    /// box has them, which it has otherwise.
    pub(crate) fn mention_keys(&self, element: Div, cx: &mut Context<Self>) -> Div {
        element
            .capture_action(cx.listener(|this, _: &MoveUp, window, cx| {
                this.move_in_list(-1, cx);
                this.edit_last(window, cx);
            }))
            .capture_action(cx.listener(|this, _: &MoveDown, _, cx| {
                this.move_in_list(1, cx);
            }))
            .capture_action(cx.listener(|this, enter: &Enter, window, cx| {
                if !enter.shift && !enter.secondary {
                    this.choose_selected(window, cx);
                }
            }))
            .capture_action(cx.listener(|this, _: &IndentInline, window, cx| {
                this.choose_selected(window, cx);
            }))
            .capture_action(cx.listener(|this, _: &Escape, _, cx| {
                if let Some(typed) = this.active_mention(cx) {
                    let start = typed.start();
                    this.mentions.clear();
                    this.mentions.closed = Some(start);
                    cx.stop_propagation();
                    cx.notify();
                } else if this.read_now(cx) {
                    cx.stop_propagation();
                }
            }))
    }

    fn choose_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(typed) = self.active_mention(cx) else {
            return;
        };
        if !self.mentions.found.is_empty() {
            cx.stop_propagation();
            self.choose_mention(self.mentions.selected, window, cx);
        } else if typed.kind == Kind::Skill && self.mentions.skills.is_none() {
            // Return while the list loads must not send a half-written name.
            cx.stop_propagation();
        }
    }

    fn move_in_list(&mut self, by: isize, cx: &mut Context<Self>) {
        let count = self.mentions.found.len();
        if self.active_mention(cx).is_none() || count == 0 {
            return;
        }
        cx.stop_propagation();
        let at = self.mentions.selected as isize + by;
        self.mentions.selected = at.rem_euclid(count as isize) as usize;
        cx.notify();
    }

    /// The list, above the message box, while a mention is typed.
    pub(crate) fn render_mentions(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let typed = self.active_mention(cx)?;
        let skill = typed.kind == Kind::Skill;
        let query = &typed.query;
        let theme = cx.theme().clone();
        let mentions = &self.mentions;
        let listed = mentions.listed.as_ref().map(|(_, _, files)| files);
        let note: Option<SharedString> = match listed {
            _ if skill => match &mentions.skills {
                None => Some("Looking for skills…".into()),
                Some(skills) if skills.is_empty() => Some("No skills are available.".into()),
                Some(_) if mentions.found.is_empty() => {
                    Some(format!("No skill matches “{query}”.").into())
                }
                Some(_) => None,
            },
            _ if self.file_source(cx).is_none() => Some(match self.shown {
                Some(_) if self.shown_run(cx).is_some_and(|run| run.coordinator) => {
                    "The project doesn’t have just one folder or repository, so there are no \
                     files to list. You can still write where one is."
                        .into()
                }
                Some(_) => "The files of this run are not known yet.".into(),
                None if self.place == Place::Here => {
                    "No folder is chosen, so there are no files to list. You can still write \
                     where one is."
                        .into()
                }
                None => "Choose where the run works to point at its files.".into(),
            }),
            None => Some("Listing the files…".into()),
            Some(Err(problem)) => Some(problem.clone()),
            Some(Ok(files)) if files.paths.is_empty() => Some("There are no files yet.".into()),
            Some(Ok(_)) if mentions.found.is_empty() => {
                Some(format!("No file or folder matches “{query}”.").into())
            }
            Some(Ok(_)) => None,
        };
        let cut = !skill && matches!(listed, Some(Ok(files)) if files.cut);
        let rows = mentions.found.iter().enumerate().map(|(at, found)| {
            let selected = at == mentions.selected;
            let icon = if skill {
                Extra::BookOpen
            } else if found.name.ends_with('/') {
                Extra::Folder
            } else {
                Extra::File
            };
            // A file is written as everywhere else, its folder giving way
            // before its name does.
            let name = match skill {
                true => {
                    h_flex()
                        .child("$")
                        .child(picker::typed(found.name.clone(), &found.letters, cx))
                }
                false => {
                    let ((folder, before), (name, after)) =
                        picker::parted(&found.name, &found.letters);
                    theme::mono(cx)
                        .flex()
                        .min_w_0()
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_color(theme.muted_foreground)
                                .child(picker::typed(folder, &before, cx)),
                        )
                        .child(div().flex_none().child(picker::typed(name, &after, cx)))
                }
            };
            h_flex()
                .id(("mention", at))
                .role(Role::ListBoxOption)
                .aria_label(if skill {
                    SharedString::from(format!("${}", found.name))
                } else {
                    found.name.clone()
                })
                .aria_selected(selected)
                .h(px(28.))
                // Its sign is over the start of the message.
                .pl(px(14.))
                .pr(px(10.))
                .gap_2()
                .rounded(theme.radius)
                .text_sm()
                .when(selected, |row| row.bg(theme.accent))
                .on_mouse_move(cx.listener(move |this, _, _, cx| {
                    if this.mentions.selected != at {
                        this.mentions.selected = at;
                        cx.notify();
                    }
                }))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.choose_mention(at, window, cx);
                }))
                .child(theme::icon(icon, cx).flex_none())
                .child(name)
                .when_some(found.description.clone(), |row, description| {
                    row.child(
                        theme::note(cx)
                            .min_w_0()
                            .flex_1()
                            .truncate()
                            .child(description),
                    )
                })
        });
        let bounds = self.composer.read(cx).input_bounds();
        let list = v_flex()
            .id("mentions")
            .role(Role::ListBox)
            .aria_label(if skill { "Skills" } else { "Files and folders" })
            .occlude()
            .w(bounds.size.width.min(px(560.)).max(px(280.)))
            .p(px(4.))
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(theme.border)
            .bg(theme.popover)
            .shadow(theme::lift(cx))
            .children(rows)
            .children(note.map(|note| theme::note(cx).px(px(14.)).py(px(6.)).child(note)))
            .when(cut, |list| {
                let cut = "Not all are listed: type more of the name.";
                list.child(theme::note(cx).px(px(14.)).py(px(6.)).child(cut))
            });
        // In line with the box, and never over what is typed: over the box
        // under a run, and on the home screen, where little is left over it,
        // under the text.
        let left = bounds.left() - INSET;
        let (anchor, top) = match self.shown.is_none() && !self.split() {
            true => (Anchor::TopLeft, bounds.bottom() + px(8.)),
            false => (Anchor::BottomLeft, bounds.top() - px(23.)),
        };
        let placed = anchored()
            .anchor(anchor)
            .position(point(left, top))
            .snap_to_window_with_margin(px(8.))
            .child(list);
        Some(deferred(placed).with_priority(1).into_any_element())
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::Command;

    use rig_core::http_client::DynHttpClient;
    use rig_core::test_utils::SequencedHttpClient;
    use runner_core::skills;
    use service::Service;

    use super::{
        Kind, Mentions, Source, Typed, chat_skills, list, mention, on_github, skill_token, typed,
    };

    fn file(text: &str, cursor: usize) -> Option<(usize, String)> {
        let typed = typed(text, cursor)?;
        assert_eq!(typed.kind, Kind::File);
        Some((typed.at, typed.query))
    }

    #[test]
    fn an_at_starts_a_mention_only_where_a_word_starts() {
        let at = |text: &str| file(text, text.len());
        assert_eq!(at("look at @src/ma"), Some((8, "src/ma".into())));
        assert_eq!(at("@"), Some((0, String::new())));
        assert_eq!(at("(@lib"), Some((1, "lib".into())));
        assert_eq!(at("mail me@example.com"), None);
        assert_eq!(at("@src done"), None, "a space ends it");
        assert_eq!(at("@\"my no"), Some((0, "my no".into())), "unless quoted");
        assert_eq!(at("@\"my notes.md\" and"), None);
        // Only up to where the typing is.
        assert_eq!(file("@src and more", 4), Some((0, "src".into())));
        assert_eq!(file("ünï @a", 8), Some((6, "a".into())));
        assert_eq!(file("@a", 9), None);
        assert_eq!(at("$run @src/$lib"), Some((5, "src/$lib".into())));
        assert_eq!(at("@\"my $notes"), Some((0, "my $notes".into())));
    }

    #[test]
    fn a_dollar_starts_a_skill_only_at_a_word_boundary() {
        assert_eq!(typed("$", 1).unwrap().start(), (Kind::Skill, 0));
        let text = "@lib é ($test-v2 later";
        let end = text.find(" later").unwrap();
        assert_eq!(
            typed(text, end),
            Some(Typed {
                kind: Kind::Skill,
                at: 9,
                end,
                query: "test-v2".into(),
            })
        );
        for text in [
            "word$run",
            "$$",
            "$run ",
            "$run.",
            "$a/b",
            "$\"two words",
            "$a_b",
            "${name}",
        ] {
            assert_eq!(typed(text, text.len()), None, "{text}");
        }
    }

    #[tokio::test]
    async fn suggestions_include_only_enabled_skills_for_this_workspace() {
        let home = tempfile::tempdir().unwrap();
        let http = DynHttpClient::new(SequencedHttpClient::new([]));
        let service = Service::open(home.path(), http).await.unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let project = skills::project_dir(workspace.path());
        let write = |dir: &Path, name: &str, enabled: bool| {
            let folder = dir.join(name);
            std::fs::create_dir_all(&folder).unwrap();
            let text = skills::skill_md(name, "Try it.", "Body");
            std::fs::write(folder.join("SKILL.md"), text).unwrap();
            if !enabled {
                std::fs::write(folder.join(skills::DISABLED), "").unwrap();
            }
        };
        write(&service.skills_dir(), "review", true);
        write(&service.skills_dir(), "off", false);
        write(&project, "review", true);
        write(&project, "release-notes", true);
        write(&project, "old", false);
        let personal = chat_skills(&service, None);
        assert_eq!(personal.len(), 1);
        assert_eq!(personal[0].name, "review");

        let mut mentions = Mentions {
            skills: Some(chat_skills(&service, Some(workspace.path()))),
            typed: typed("$", 1),
            ..Mentions::default()
        };
        mentions.find_skills();
        let names: Vec<_> = mentions.found.iter().map(|found| &*found.name).collect();
        assert_eq!(names, ["release-notes", "review"]);
        mentions.selected = 1;
        mentions.typed = typed("$rln", 4);
        mentions.find_skills();
        assert_eq!(mentions.selected, 0);
        assert_eq!(mentions.found.len(), 1);
        let hit = &mentions.found[0];
        assert_eq!(hit.description.as_deref(), Some("Try it."));
        assert_eq!(skill_token(&hit.name).text().as_ref(), "$release-notes");
    }

    #[test]
    fn a_path_is_written_so_it_reads_back_whole() {
        assert_eq!(mention("src/main.rs"), "@src/main.rs");
        assert_eq!(
            mention("docs/release notes.md"),
            "@\"docs/release notes.md\""
        );
        assert_eq!(mention("src/"), "@src/");
    }

    #[test]
    fn only_repositories_on_github_are_read_there() {
        let name = |repo: &str| on_github(repo);
        assert_eq!(
            name("https://github.com/acme/web").as_deref(),
            Some("acme/web")
        );
        assert_eq!(
            name("https://github.com/acme/web.git").as_deref(),
            Some("acme/web")
        );
        assert_eq!(name("https://gitlab.com/acme/web"), None);
        assert_eq!(name("https://github.com/acme"), None);
        assert_eq!(name("https://github.com/acme/web/../x"), None);
    }

    fn git(folder: &Path, args: &[&str]) {
        let done = Command::new("git")
            .args(args)
            .current_dir(folder)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "a")
            .env("GIT_AUTHOR_EMAIL", "a@example.com")
            .env("GIT_COMMITTER_NAME", "a")
            .env("GIT_COMMITTER_EMAIL", "a@example.com")
            .output()
            .unwrap();
        assert!(done.status.success(), "{done:?}");
    }

    #[tokio::test]
    async fn a_folder_lists_what_git_does_not_ignore_shallowest_first() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path();
        for file in [
            "README.md",
            "src/main.rs",
            "src/deep/mod.rs",
            "target/out",
            ".github/ci.yml",
        ] {
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "x").unwrap();
        }
        std::fs::write(root.join(".gitignore"), "target/\n").unwrap();
        let listed = |source| async { list(source, None).await.unwrap().paths };
        let all = [
            ".github/",
            ".gitignore",
            "README.md",
            "src/",
            ".github/ci.yml",
            "src/deep/",
            "src/main.rs",
            "src/deep/mod.rs",
        ];
        // Not in a repository, and in one, whose own folder is left out.
        assert_eq!(listed(Source::Folder(root.into())).await, all);
        git(root, &["init", "-q", "-b", "main"]);
        assert_eq!(listed(Source::Folder(root.into())).await, all);

        // A branch, as a copy that starts from it has it.
        git(root, &["add", "-A"]);
        git(root, &["commit", "-q", "-m", "one"]);
        git(root, &["switch", "-q", "-c", "other"]);
        std::fs::write(root.join("new.txt"), "x").unwrap();
        let main = listed(Source::Branch(root.into(), "main".into())).await;
        assert_eq!(main, all);
        let made = list(Source::Branch(root.into(), "--gone".into()), None).await;
        assert!(made.is_err());
        let elsewhere = Source::GitHub {
            repo: "https://gitlab.com/acme/web".into(),
            branch: "main".into(),
        };
        let why = list(elsewhere, None).await.unwrap_err().to_string();
        assert!(why.contains("only for repositories on GitHub"), "{why}");
    }
}
