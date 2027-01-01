//! Discover, review and update skills without leaving Plugins.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use service::catalog::{Listing, Preview, Source};

use super::*;

pub(super) struct Discover {
    results: Vec<Listing>,
    message: Option<SharedString>,
    /// There was no answer, so it is worth another try.
    failed: bool,
    search: Option<Task<()>>,
    download: Option<Task<()>>,
    review: Option<Review>,
    saving: bool,
    scroll: ScrollHandle,
}

impl Default for Discover {
    fn default() -> Self {
        Self {
            results: catalog::featured(),
            message: None,
            failed: false,
            search: None,
            download: None,
            review: None,
            saving: false,
            scroll: ScrollHandle::new(),
        }
    }
}

struct Review {
    preview: Arc<Preview>,
    project: bool,
    old: Option<Installed>,
    changes: BTreeMap<String, String>,
    comparing: bool,
    file: String,
}

fn changes(
    old: &BTreeMap<String, String>,
    new: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let names = old.keys().chain(new.keys()).collect::<BTreeSet<_>>();
    names
        .into_iter()
        .filter_map(|name| {
            let (before, after) = (old.get(name), new.get(name));
            if before == after {
                return None;
            }
            let diff = match (before, after) {
                (None, Some(text)) => format!("Added: {name}\n\n{text}"),
                (Some(text), None) => format!("Removed: {name}\n\n{text}"),
                (Some(before), Some(after)) => similar::TextDiff::configure()
                    .timeout(Duration::from_millis(80))
                    .diff_lines(before, after)
                    .unified_diff()
                    .header("Installed", "Update")
                    .to_string(),
                _ => unreachable!(),
            };
            Some((name.clone(), diff))
        })
        .collect()
}

/// Why skills.sh or GitHub gave no answer. How the network says it is no help.
fn told(error: &anyhow::Error) -> SharedString {
    let why: Vec<_> = error.chain().map(ToString::to_string).collect();
    match why.iter().any(|why| why.contains("error sending request")) {
        true => "Couldn’t reach skills.sh. Check your connection, then try again.".into(),
        false => why.join(" ").into(),
    }
}

impl PluginsPage {
    pub(super) fn reload_skills(&mut self) {
        self.skills = catalog::installed(&self.service.skills_dir());
        self.project_skills = self
            .skill_folder
            .as_deref()
            .map(|path| catalog::installed(&skills::project_dir(path)))
            .unwrap_or_default();
    }

    pub(super) fn skill_changed(&mut self, result: anyhow::Result<()>, cx: &mut Context<Self>) {
        self.error = result.err().map(|err| format!("{err:#}").into());
        self.reload_skills();
        if self.error.is_none() && self.cloud.state().borrow().server.is_some() {
            let cloud = self.cloud.clone();
            let work = tokio::spawn(async move { cloud.sync_setup().await });
            cx.spawn(async move |this, cx| {
                if let Ok(Err(error)) = work.await {
                    this.update(cx, |this, cx| {
                        this.error = Some(
                            format!(
                                "Saved on this Mac, but could not sync with the cloud: {error:#}"
                            )
                            .into(),
                        );
                        cx.notify();
                    })
                    .ok();
                }
            })
            .detach();
        }
        cx.notify();
    }

    pub(super) fn search_skills(&mut self, cx: &mut Context<Self>) {
        cx.notify();
        // Dropping the old task cancels both the timer and any pending request.
        self.discover.search = None;
        if self.shown != Shown::Skills {
            return;
        }
        let query = self.search.read(cx).value().trim().to_owned();
        self.discover.message = None;
        self.discover.failed = false;
        self.discover.results.clear();
        if query.is_empty() {
            self.discover.results = catalog::featured();
        } else if query.contains("://") {
            match Source::from_url(&query) {
                Ok(source) => self.discover.results.push(Listing {
                    source,
                    about: "From your link".into(),
                }),
                Err(error) => self.discover.message = Some(error.to_string().into()),
            }
        } else if query.chars().count() < 2 {
            self.discover.message =
                Some("Type at least two characters to search skills.sh.".into());
        } else if query.len() > 256 {
            self.discover.message = Some("Try a shorter search.".into());
        } else {
            self.discover.search = Some(cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(300))
                    .await;
                let work = tokio::spawn(async move { catalog::search(&query).await });
                let _stop = Abort(work.abort_handle());
                let result = work.await.map_err(anyhow::Error::from).flatten();
                this.update(cx, |this, cx| {
                    let discover = &mut this.discover;
                    discover.search = None;
                    match result {
                        Ok(results) if results.is_empty() => {
                            discover.message = Some("No skills on skills.sh match that.".into())
                        }
                        Ok(results) => discover.results = results,
                        Err(error) => {
                            discover.message = Some(told(&error));
                            discover.failed = true;
                        }
                    }
                    cx.notify();
                })
                .ok();
            }));
        }
    }

    pub(super) fn open_link(&mut self, cx: &mut Context<Self>) {
        let query = self.search.read(cx).value();
        match Source::from_url(&query) {
            Ok(source) => self.review(source, None, cx),
            Err(_) => {
                self.discover.message =
                    Some("Paste a skills.sh link in the search field, then press Return.".into());
                cx.notify();
            }
        }
    }

    pub(super) fn review(
        &mut self,
        source: Source,
        update: Option<(Installed, bool)>,
        cx: &mut Context<Self>,
    ) {
        self.error = None;
        self.discover.scroll.set_offset(Point::default());
        let work = tokio::spawn(async move {
            let preview = catalog::preview(source).await?;
            let project = update.as_ref().is_some_and(|(_, project)| *project);
            let old = update.map(|(old, _)| old);
            let changes = match &old {
                Some(old) => changes(&old.unchanged_files()?, preview.files()),
                None => BTreeMap::new(),
            };
            let file = changes
                .first_key_value()
                .map_or_else(|| "SKILL.md".to_owned(), |(path, _)| path.clone());
            Ok::<_, anyhow::Error>(Review {
                preview: Arc::new(preview),
                project,
                old,
                comparing: !changes.is_empty(),
                changes,
                file,
            })
        });
        let stop = Abort(work.abort_handle());
        self.discover.download = Some(cx.spawn(async move |this, cx| {
            let _stop = stop;
            let result = work.await.map_err(anyhow::Error::from).flatten();
            this.update(cx, |this, cx| {
                this.discover.download = None;
                match result {
                    Ok(review) => this.discover.review = Some(review),
                    Err(error) => this.error = Some(told(&error)),
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn install(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(review) = &self.discover.review else {
            return;
        };
        if self.discover.saving {
            return;
        }
        let folder = review.project.then(|| self.skill_folder.clone().unwrap());
        let (preview, old) = (review.preview.clone(), review.old.clone());
        let service = self.service.clone();
        self.discover.saving = true;
        let work = tokio::task::spawn_blocking(move || {
            service.install_skill(folder.as_deref(), &preview, old.as_ref())
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = work.await.map_err(anyhow::Error::from).flatten();
            this.update_in(cx, |this, window, cx| {
                this.discover.saving = false;
                this.discover.review = None;
                // A pasted link or semantic query won't match the new local row.
                if result.is_ok() && this.shown == Shown::Skills {
                    this.search
                        .update(cx, |field, cx| field.set_value("", window, cx));
                    this.search_skills(cx);
                }
                this.skill_changed(result, cx);
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Skills of others, which can be read before they are installed.
    pub(super) fn render_discover(&self, cx: &Context<Self>) -> Div {
        let discover = &self.discover;
        let rows = discover.results.iter().enumerate().map(|(at, result)| {
            let source = result.source.clone();
            let mut all = self.skills.iter().chain(&self.project_skills);
            let have = all.any(|item| item.source.as_ref() == Some(&source));
            let have = have.then(|| state("Installed", cx));
            let repo = beside(source.repo().to_owned(), cx).into_any_element();
            let (name, about) = (source.name().to_owned(), result.about.clone());
            let preview = Button::new(("preview", at))
                .small()
                .outline()
                .label("Preview")
                .accessibility_label(format!("Preview {} from {}", source.name(), source.repo()))
                .on_click(cx.listener(move |this, _, _, cx| this.review(source.clone(), None, cx)));
            settings::row()
                .child(icon_tile(Extra::BookOpen, cx))
                .child(words(
                    name,
                    [repo].into_iter().chain(have),
                    div().truncate().child(about),
                    cx,
                ))
                .child(preview.flex_none())
        });
        let title = match self.search.read(cx).value().trim().is_empty() {
            true => "Featured skills",
            false => "On skills.sh",
        };
        let site = Button::new("skills-sh")
            .small()
            .ghost()
            // So that its text ends where the card under it does.
            .mr(px(-8.))
            .text_color(cx.theme().muted_foreground)
            .icon(theme::icon(IconName::ExternalLink, cx))
            .label("Open skills.sh")
            .on_click(|_, _, cx| cx.open_url("https://skills.sh/"));
        let message = discover.message.clone().map(|message| {
            let again = discover.failed.then(|| {
                Button::new("search-again")
                    .small()
                    .outline()
                    .label("Try again")
                    .on_click(cx.listener(|this, _, _, cx| this.search_skills(cx)))
            });
            v_flex()
                .gap(px(8.))
                .child(theme::note(cx).line_height(px(17.)).child(message))
                .children(again.map(|again| h_flex().child(again)))
        });
        let searching = discover.search.is_some();
        settings::section(title, "", Some(site), cx)
            .when(searching, |part| {
                part.child(theme::note(cx).child(waits("Searching skills.sh…")))
            })
            .children(message)
            .when(!discover.results.is_empty(), |part| {
                part.child(settings::rows(rows, cx))
            })
    }

    /// All there is in a skill, before it is installed or updated.
    pub(super) fn render_review(&self, cx: &Context<Self>) -> Option<Div> {
        let discover = &self.discover;
        if discover.review.is_none() && discover.download.is_none() {
            return None;
        }
        let back = Button::new("back-to-skills")
            .small()
            .ghost()
            .text_color(cx.theme().muted_foreground)
            .icon(theme::icon(IconName::ChevronLeft, cx))
            .label("Plugins")
            .accessibility_label("Back to Plugins")
            .disabled(discover.saving)
            .on_click(cx.listener(|this, _, _, cx| {
                this.discover.download = None;
                this.discover.review = None;
                cx.notify();
            }));
        let parts = settings::column()
            .pb(px(40.))
            .gap(px(20.))
            .child(h_flex().mx(px(-8.)).child(back));
        let page = |parts: Div| {
            let parts = settings::scroll("skill-preview", &discover.scroll, parts);
            v_flex()
                .size_full()
                .child(div().flex_1().min_h_0().child(parts))
        };
        let Some(review) = discover.review.as_ref() else {
            let waits = waits("Checking the download against GitHub…");
            return Some(page(parts.child(theme::note(cx).child(waits))));
        };
        let source = review.preview.source();
        let files = review.preview.files();
        let about = skills::description(&files["SKILL.md"]).unwrap_or_default();
        let link = |id: &'static str, name: String, url: String| {
            Button::new(id)
                .small()
                .outline()
                .icon(theme::icon(IconName::ExternalLink, cx))
                .label(name)
                .on_click(move |_, _, cx| cx.open_url(&url))
        };
        let github = format!("https://github.com/{}", source.repo());
        let version = format!(
            "Version {}, {}",
            review.preview.version(),
            match files.len() {
                1 => "1 file".into(),
                many => format!("{many} files"),
            }
        );
        let links = h_flex()
            .flex_wrap()
            .gap(px(8.))
            .child(link("open-repo", source.repo().into(), github))
            .child(link("open-skill", "skills.sh".into(), source.url()))
            .child(theme::note(cx).child(version));
        let title = settings::title(source.name().to_owned(), about, None, cx);
        let parts = parts
            .child(title)
            .child(links)
            .child(self.render_files(review, cx));
        Some(page(parts).child(settings::footer(self.render_install(review, cx), cx)))
    }

    /// The files of a skill, or what an update changes in them.
    fn render_files(&self, review: &Review, cx: &Context<Self>) -> Div {
        let theme = cx.theme();
        let files = match review.comparing {
            true => &review.changes,
            false => review.preview.files(),
        };
        let mut paths: Vec<_> = files.keys().collect();
        paths.sort_by_key(|path| path.as_str() != "SKILL.md");
        let list = v_flex()
            .id("skill-files")
            .flex_none()
            .w(px(190.))
            .max_h(px(342.))
            .overflow_y_scroll()
            .gap(px(2.))
            .children(paths.into_iter().enumerate().map(|(at, path)| {
                let path = path.clone();
                let name = settings::file(&path, cx);
                let chosen = review.file == path;
                div()
                    .id(("skill-file", at))
                    .role(Role::Button)
                    .aria_label(path.clone())
                    .tab_index(0)
                    .px(px(7.))
                    .py(px(3.))
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(transparent_black())
                    .focus_visible(|row| row.border_color(theme.ring))
                    .map(|row| match chosen {
                        true => row.bg(theme.list_active),
                        false => row.hover(|row| row.bg(theme.list_hover)),
                    })
                    .child(name)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(review) = &mut this.discover.review {
                            review.file = path.clone();
                            cx.notify();
                        }
                    }))
            }));
        let mode = TabBar::new("skill-compare")
            .segmented()
            .selected_index(usize::from(!review.comparing))
            .child(Tab::new().label(format!("Changes ({})", review.changes.len())))
            .child(Tab::new().label("All files"))
            .on_click(cx.listener(|this, at: &usize, _, cx| {
                if let Some(review) = &mut this.discover.review {
                    review.comparing = *at == 0;
                    review.file = if review.comparing {
                        review.changes.keys().next().unwrap().clone()
                    } else {
                        "SKILL.md".into()
                    };
                    cx.notify();
                }
            }));
        let text = theme::block(
            SharedString::from(format!("preview-{}-{}", review.comparing, review.file)),
            visible(&files[&review.file]).into(),
            px(340.),
            cx,
        );
        v_flex()
            .gap(px(12.))
            .when(!review.changes.is_empty(), |parts| {
                parts.child(h_flex().child(mode))
            })
            .child(
                h_flex()
                    .flex_wrap()
                    .items_start()
                    .gap(px(12.))
                    .when(files.len() > 1, |parts| parts.child(list))
                    .child(div().flex_1().min_w(px(280.)).child(text)),
            )
    }

    /// Whom to install it for, and what that does.
    fn render_install(&self, review: &Review, cx: &Context<Self>) -> Div {
        let saving = self.discover.saving;
        let source = review.preview.source();
        let updating = review.old.is_some();
        let installed = match review.project {
            true => &self.project_skills,
            false => &self.skills,
        };
        let conflict = installed
            .iter()
            .find(|entry| entry.skill.name == source.name());
        let note = match (updating, conflict) {
            (true, _) if review.changes.is_empty() => "This skill is up to date.".to_owned(),
            (false, Some(item)) if item.source.as_ref() == Some(source) => {
                "Already installed here. Check for updates from its menu in Plugins.".to_owned()
            }
            (false, Some(_)) => {
                "Another skill has this name here. It won’t be replaced.".to_owned()
            }
            _ if review.project => format!(
                "Saves files in {}. Commit them to share with your team.",
                short(&skills::project_dir(self.skill_folder.as_ref().unwrap()))
            ),
            _ => "Available in all your projects, including cloud runs when connected.".to_owned(),
        };
        let can = match updating {
            true => !review.changes.is_empty(),
            false => conflict.is_none(),
        };
        let scope = TabBar::new("install-for")
            .segmented()
            .selected_index(usize::from(review.project))
            .child(Tab::new().label("For me"))
            .child(Tab::new().label("This project"))
            .on_click(cx.listener(|this, at: &usize, _, cx| {
                if let Some(review) = &mut this.discover.review {
                    review.project = *at == 1;
                    cx.notify();
                }
            }));
        let install = Button::new("install-skill")
            .primary()
            .label(if updating {
                "Update skill"
            } else {
                "Install skill"
            })
            .disabled(!can || saving)
            .loading(saving)
            .on_click(cx.listener(|this, _, window, cx| this.install(window, cx)));
        v_flex()
            .gap(px(10.))
            .child(div().text_sm().line_height(px(20.)).child(
                "Only install instructions you trust. Nothing runs during installation, and the \
                 skill gets no extra permissions.",
            ))
            .child(
                h_flex()
                    .gap(px(12.))
                    .when(!updating && self.skill_folder.is_some() && !saving, |row| {
                        row.child(scope)
                    })
                    .child(
                        theme::note(cx)
                            .flex_1()
                            .min_w_0()
                            .line_height(px(17.))
                            .child(note),
                    )
                    .child(install),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{BTreeMap, changes};

    #[test]
    fn review_shows_added_removed_and_modified_files() {
        let before = BTreeMap::from([
            ("same".into(), "a".into()),
            ("gone".into(), "b".into()),
            ("changed".into(), "first\n".into()),
        ]);
        let after = BTreeMap::from([
            ("same".into(), "a".into()),
            ("new".into(), "c".into()),
            ("changed".into(), "second\n".into()),
        ]);
        let diff = changes(&before, &after);
        assert_eq!(diff.len(), 3);
        assert!(diff["gone"].starts_with("Removed:"));
        assert!(diff["new"].starts_with("Added:"));
        assert!(diff["changed"].contains("-first\n+second"));
    }
}
