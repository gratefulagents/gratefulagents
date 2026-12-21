//! Discover, review and update skills without leaving Plugins.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use gpui_kit::component::Disableable as _;
use service::catalog::{Listing, Preview, Source};

use super::*;

pub(super) struct Discover {
    results: Vec<Listing>,
    message: Option<SharedString>,
    search: Option<Task<()>>,
    download: Option<Task<()>>,
    review: Option<Review>,
    saving: bool,
}

impl Default for Discover {
    fn default() -> Self {
        Self {
            results: catalog::featured(),
            message: None,
            search: None,
            download: None,
            review: None,
            saving: false,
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
        self.removing = None;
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
                            discover.message =
                                Some("No matching GitHub skills on skills.sh.".into())
                        }
                        Ok(results) => discover.results = results,
                        Err(err) => discover.message = Some(format!("{err:#}").into()),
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
        self.removing = None;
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
                    Err(err) => this.error = Some(format!("{err:#}").into()),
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

    pub(super) fn render_discover(&self, cx: &Context<Self>) -> Div {
        let discover = &self.discover;
        let featured = self.search.read(cx).value().trim().is_empty();
        let rows = discover.results.iter().enumerate().map(|(at, result)| {
            let source = result.source.clone();
            let installed = self
                .skills
                .iter()
                .chain(&self.project_skills)
                .any(|item| item.source.as_ref() == Some(&source));
            let words = words(
                source.name().to_owned().into(),
                div()
                    .truncate()
                    .child(source.repo().to_owned())
                    .into_any_element(),
                result.about.clone(),
                cx,
            );
            let preview = Button::new(("preview", at))
                .small()
                .outline()
                .label(if installed { "Installed" } else { "Preview" })
                .accessibility_label(format!("Preview {} from {}", source.name(), source.repo()))
                .on_click(cx.listener(move |this, _, _, cx| this.review(source.clone(), None, cx)));
            theme::row(
                icon_tile(gpui_kit::assets::IconName::BookOpen, cx),
                h_flex().gap_3().child(words).child(preview),
                cx,
            )
        });
        v_flex()
            .child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().text_sm().font_semibold().child(if featured {
                        "Featured skills"
                    } else {
                        "Discover"
                    }))
                    .child(
                        Button::new("skills-sh")
                            .small()
                            .link()
                            .label("skills.sh ↗")
                            .on_click(|_, _, cx| cx.open_url("https://skills.sh/")),
                    ),
            )
            .when(discover.search.is_some(), |view| {
                view.child(
                    h_flex()
                        .pt_2()
                        .gap_2()
                        .child(Spinner::new().xsmall())
                        .child(theme::note(cx).child("Searching skills.sh…")),
                )
            })
            .children(
                discover
                    .message
                    .clone()
                    .map(|message| theme::note(cx).pt_2().child(message)),
            )
            .children(rows)
    }

    pub(super) fn render_review(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let discover = &self.discover;
        if discover.review.is_none() && discover.download.is_none() {
            return None;
        }
        let (page, parts) = theme::page("skill-preview");
        let back = Button::new("back-to-skills")
            .small()
            .ghost()
            .label("‹ Back to Plugins")
            .disabled(discover.saving)
            .on_click(cx.listener(|this, _, _, cx| {
                this.discover.download = None;
                this.discover.review = None;
                cx.notify();
            }));
        let parts = parts.child(h_flex().child(back));
        if discover.download.is_some() {
            return Some(
                page.child(
                    parts.child(
                        h_flex()
                            .gap_2()
                            .child(Spinner::new().small())
                            .child("Checking the download against GitHub…"),
                    ),
                )
                .into_any_element(),
            );
        }
        let review = discover.review.as_ref()?;
        let source = review.preview.source();
        let updating = review.old.is_some();
        let preview = review.preview.files();
        let count = preview.len();
        let url = source.url();
        let github = format!("https://github.com/{}", source.repo());
        let head = v_flex()
            .gap_1()
            .child(
                div()
                    .text_xl()
                    .font_semibold()
                    .child(source.name().to_owned()),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("open-repo")
                            .small()
                            .link()
                            .label(format!("{} ↗", source.repo()))
                            .on_click(move |_, _, cx| cx.open_url(&github)),
                    )
                    .child(theme::note(cx).child(format!(
                        "{} · {count} {}",
                        review.preview.version(),
                        if count == 1 { "file" } else { "files" }
                    )))
                    .child(
                        Button::new("open-skill")
                            .small()
                            .link()
                            .label("skills.sh ↗")
                            .on_click(move |_, _, cx| cx.open_url(&url)),
                    ),
            )
            .child(
                div()
                    .pt_2()
                    .text_sm()
                    .child(skills::description(&preview["SKILL.md"]).unwrap_or_default()),
            );
        let files = if review.comparing {
            &review.changes
        } else {
            preview
        };
        let mut paths: Vec<_> = files.keys().collect();
        paths.sort_by_key(|path| path.as_str() != "SKILL.md");
        let list = v_flex()
            .id("skill-files")
            .gap_1()
            .w(px(190.))
            .max_h(px(342.))
            .overflow_y_scroll()
            .children(paths.into_iter().enumerate().map(|(at, name)| {
                let name = name.clone();
                let selected = review.file == name;
                div()
                    .id(("skill-file", at))
                    .role(Role::Button)
                    .aria_label(name.clone())
                    .tab_index(0)
                    .px_2()
                    .py_1()
                    .rounded(cx.theme().radius)
                    .cursor_pointer()
                    .text_sm()
                    .when(selected, |row| row.bg(cx.theme().muted).font_medium())
                    .hover(|row| row.bg(cx.theme().muted))
                    .child(theme::unbroken(&name))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(review) = &mut this.discover.review {
                            review.file = name.clone();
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
        let content = v_flex()
            .gap_2()
            .when(!review.changes.is_empty(), |view| {
                view.child(h_flex().child(mode))
            })
            .child(
                h_flex()
                    .items_start()
                    .gap_2()
                    .when(files.len() > 1, |view| view.child(list))
                    .child(
                        v_flex()
                            .min_w_0()
                            .flex_1()
                            .gap_1()
                            .child(theme::note(cx).child(review.file.clone()))
                            .child(theme::block(
                                SharedString::from(format!(
                                    "preview-{}-{}",
                                    review.comparing, review.file
                                )),
                                visible(&files[&review.file]).into(),
                                px(320.),
                                cx,
                            )),
                    ),
            );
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
        let installed = if review.project {
            &self.project_skills
        } else {
            &self.skills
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
        let available = if updating {
            !review.changes.is_empty()
        } else {
            conflict.is_none()
        };
        let footer = v_flex().gap_2()
            .child(div().text_sm().child("Only install instructions you trust. Nothing runs during installation, and the skill gets no extra permissions."))
            .child(h_flex().gap_3()
                .when(!updating && self.skill_folder.is_some() && !discover.saving, |row| row.child(scope))
                .child(div().flex_1())
                .child(Button::new("install-skill").primary().label(if updating { "Update skill" } else { "Install skill" })
                    .disabled(!available || discover.saving).loading(discover.saving)
                    .on_click(cx.listener(|this, _, window, cx| this.install(window, cx)))))
            .child(theme::note(cx).child(note));
        Some(
            page.child(parts.child(head).child(content).child(footer))
                .into_any_element(),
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
