//! Pointing the agent at files and folders. Typing @ in the message box lists
//! those of the project, narrowed by what follows it, and the one chosen goes
//! into the message as `@path`, which the agent is told about. Only the path
//! goes: the agent reads what it needs, in its own copy, as it is then.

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
use service::Start;

use crate::app::{Abort, App};
use crate::fuzzy;
use crate::runs::Place;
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

/// The @ being typed, and the files it finds.
#[derive(Default)]
pub struct Mentions {
    /// What was listed last, from where, and when.
    listed: Option<(Source, Instant, Result<Arc<Files>, SharedString>)>,
    reading: Option<(Source, Task<()>)>,
    typed: Option<Typed>,
    found: Vec<Found>,
    selected: usize,
    searching: Option<Task<()>>,
    /// The @ the list was closed at, which it stays closed for.
    closed: Option<usize>,
}

/// An @ and what follows it, up to where the typing is.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Typed {
    at: usize,
    end: usize,
    query: String,
}

#[derive(Clone)]
struct Found {
    path: SharedString,
    letters: Vec<Range<usize>>,
}

/// The @ being typed in `text` up to `cursor`: where it is, and what follows
/// it, without the quote that a path with spaces starts with. None for an @
/// inside a word, as in an email address.
pub fn typed(text: &str, cursor: usize) -> Option<(usize, String)> {
    let before = text.get(..cursor)?;
    let at = before.rfind('@')?;
    let starts = before[..at].chars().next_back();
    if starts.is_some_and(|c| !c.is_whitespace() && !"([{\"'".contains(c)) {
        return None;
    }
    let after = &before[at + 1..];
    let query = match after.strip_prefix('"') {
        Some(quoted) if !quoted.contains(['"', '\n']) => quoted,
        Some(_) => return None,
        None if after.contains(char::is_whitespace) => return None,
        None => after,
    };
    Some((at, query.to_owned()))
}

/// How `path` is written in a message.
pub fn mention(path: &str) -> String {
    match path.contains(char::is_whitespace) {
        true => format!("@\"{path}\""),
        false => format!("@{path}"),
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

    /// See whether an @ is being typed, now that the message has changed.
    pub(crate) fn mention_typed(&mut self, cx: &mut Context<Self>) {
        let composer = self.composer.read(cx);
        let cursor = composer.cursor();
        let mentioned: Vec<Range<usize>> = composer.tokens().iter().map(|t| t.range()).collect();
        let typed = typed(&composer.value(), cursor);
        // Not one already chosen.
        let typed = typed.filter(|(at, _)| !mentioned.iter().any(|range| range.contains(at)));
        let mentions = &mut self.mentions;
        let Some((at, query)) = typed else {
            mentions.typed = None;
            mentions.closed = None;
            return;
        };
        if mentions.closed == Some(at) {
            return;
        }
        mentions.closed = None;
        let typed = Typed {
            at,
            end: cursor,
            query,
        };
        if mentions.typed.as_ref() == Some(&typed) {
            return;
        }
        if mentions.typed.as_ref().is_none_or(|before| before.at != at) {
            mentions.selected = 0;
            mentions.found.clear();
        }
        mentions.typed = Some(typed);
        self.read_files(cx);
        self.find_files(cx);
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
        let (query, files) = (typed.query.clone(), files.clone());
        let found = cx.background_spawn(async move {
            let paths = files.paths.iter().map(String::as_str);
            let hits = fuzzy::search(&query, paths, SHOWN);
            let found = hits.into_iter().map(|hit| Found {
                path: files.paths[hit.at].clone().into(),
                letters: hit.letters,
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
                    .is_some_and(|typed| typed.query == query)
                {
                    mentions.selected = mentions.selected.min(found.len().saturating_sub(1));
                    mentions.found = found;
                    cx.notify();
                }
            })
            .ok();
        }));
    }

    /// Whether the list is open, where the typing is.
    fn mentioning(&self, cx: &gpui_kit::App) -> bool {
        let cursor = self.composer.read(cx).cursor();
        self.mentions
            .typed
            .as_ref()
            .is_some_and(|typed| typed.end == cursor)
    }

    /// Put the file or folder found `at` into the message in place of what
    /// was typed, as one piece that is deleted whole.
    fn choose_file(&mut self, at: usize, window: &mut Window, cx: &mut Context<Self>) {
        let mentions = &mut self.mentions;
        let (Some(typed), Some(found)) = (mentions.typed.take(), mentions.found.get(at)) else {
            return;
        };
        let token = InlineToken::new(found.path.clone(), mention(&found.path));
        mentions.found.clear();
        self.composer.update(cx, |composer, cx| {
            if composer
                .replace_range_with_token(typed.at..typed.end, token, window, cx)
                .is_err()
            {
                return;
            }
            let after = composer.value()[composer.cursor()..].chars().next();
            if after.is_none_or(|c| !c.is_whitespace()) {
                composer.insert(" ", window, cx);
            }
        });
        cx.notify();
    }

    /// The keys that work in the list while it is open, before the message
    /// box has them, which it has otherwise.
    pub(crate) fn mention_keys(&self, element: Div, cx: &mut Context<Self>) -> Div {
        element
            .capture_action(cx.listener(|this, _: &MoveUp, _, cx| {
                this.move_in_list(-1, cx);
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
                if this.mentioning(cx) {
                    let typed = this.mentions.typed.take();
                    this.mentions.closed = typed.map(|typed| typed.at);
                    cx.stop_propagation();
                    cx.notify();
                } else if this.read_now(cx) {
                    cx.stop_propagation();
                }
            }))
    }

    fn choose_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.mentioning(cx) && !self.mentions.found.is_empty() {
            cx.stop_propagation();
            self.choose_file(self.mentions.selected, window, cx);
        }
    }

    fn move_in_list(&mut self, by: isize, cx: &mut Context<Self>) {
        let count = self.mentions.found.len();
        if !self.mentioning(cx) || count == 0 {
            return;
        }
        cx.stop_propagation();
        let at = self.mentions.selected as isize + by;
        self.mentions.selected = at.rem_euclid(count as isize) as usize;
        cx.notify();
    }

    /// The list, above the message box, while an @ is typed.
    pub(crate) fn render_mentions(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.mentioning(cx) {
            return None;
        }
        let theme = cx.theme().clone();
        let mentions = &self.mentions;
        let listed = mentions.listed.as_ref().map(|(_, _, files)| files);
        let note: Option<SharedString> = match listed {
            _ if self.file_source(cx).is_none() => Some(match self.shown {
                Some(_) => "The files of this run are not known yet.".into(),
                None => "Choose where the run works to point at its files.".into(),
            }),
            None => Some("Listing the files…".into()),
            Some(Err(problem)) => Some(problem.clone()),
            Some(Ok(_)) if mentions.found.is_empty() => {
                let query = mentions.typed.as_ref().map_or("", |typed| &typed.query);
                Some(format!("No file or folder matches “{query}”.").into())
            }
            Some(Ok(_)) => None,
        };
        let cut = matches!(listed, Some(Ok(files)) if files.cut);
        let rows = mentions.found.iter().enumerate().map(|(at, found)| {
            let selected = at == mentions.selected;
            let folder = found.path.ends_with('/');
            let icon = if folder { Extra::Folder } else { Extra::File };
            let typed = HighlightStyle {
                color: Some(theme.foreground),
                font_weight: Some(FontWeight::BOLD),
                ..Default::default()
            };
            let marked = found
                .letters
                .iter()
                .cloned()
                .map(|letters| (letters, typed));
            h_flex()
                .id(("mention", at))
                .role(Role::ListBoxOption)
                .aria_label(found.path.clone())
                .aria_selected(selected)
                .h(px(28.))
                .px_2()
                .gap_2()
                .rounded(theme.radius)
                .text_sm()
                .text_color(theme.muted_foreground)
                .cursor_pointer()
                .when(selected, |row| {
                    row.bg(theme.list_active).text_color(theme.foreground)
                })
                .hover(|row| row.bg(theme.list_hover))
                .on_mouse_move(cx.listener(move |this, _, _, cx| {
                    if this.mentions.selected != at {
                        this.mentions.selected = at;
                        cx.notify();
                    }
                }))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.choose_file(at, window, cx);
                    this.composer
                        .update(cx, |composer, cx| composer.focus(window, cx));
                }))
                .child(theme::icon(icon, cx).flex_none())
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .child(StyledText::new(found.path.clone()).with_highlights(marked)),
                )
        });
        let bounds = self.composer.read(cx).input_bounds();
        let list = v_flex()
            .id("mentions")
            .role(Role::ListBox)
            .aria_label("Files and folders")
            .occlude()
            .w(bounds.size.width.min(px(560.)).max(px(280.)))
            .p_1()
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(theme.border)
            .bg(theme.popover)
            .shadow_md()
            .children(rows)
            .children(note.map(|note| theme::note(cx).px_2().py_1().child(note)))
            .when(cut, |list| {
                let cut = "Not all are listed: type more of the name.";
                list.child(theme::note(cx).px_2().py_1().child(cut))
            });
        let at = point(bounds.left() - px(6.), bounds.top() - px(10.));
        let placed = anchored()
            .anchor(Anchor::BottomLeft)
            .position(at)
            .snap_to_window_with_margin(px(8.))
            .child(list);
        Some(deferred(placed).with_priority(1).into_any_element())
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::Command;

    use super::{Source, list, mention, on_github, typed};

    #[test]
    fn an_at_starts_a_mention_only_where_a_word_starts() {
        let at = |text: &str| typed(text, text.len());
        assert_eq!(at("look at @src/ma"), Some((8, "src/ma".into())));
        assert_eq!(at("@"), Some((0, String::new())));
        assert_eq!(at("(@lib"), Some((1, "lib".into())));
        assert_eq!(at("mail me@example.com"), None);
        assert_eq!(at("@src done"), None, "a space ends it");
        assert_eq!(at("@\"my no"), Some((0, "my no".into())), "unless quoted");
        assert_eq!(at("@\"my notes.md\" and"), None);
        // Only up to where the typing is.
        assert_eq!(typed("@src and more", 4), Some((0, "src".into())));
        assert_eq!(typed("ünï @a", 8), Some((6, "a".into())));
        assert_eq!(typed("@a", 9), None);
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
