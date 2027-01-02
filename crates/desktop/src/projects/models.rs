//! A choice belongs to the project until its conversation has a run of its own.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use gpui_kit::{AnyElement, App, Context};
use runner_core::mcp::write_private;

use super::Page;
use crate::app::App as Main;
use crate::runs::Place;

pub(crate) struct DraftModels {
    file: PathBuf,
    choices: Result<HashMap<String, String>>,
}

impl DraftModels {
    pub(crate) fn open(home: &Path) -> Self {
        let file = home.join("coordinator-models.json");
        let choices = match std::fs::read(&file) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(Into::into),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(HashMap::new()),
            Err(error) => Err(error.into()),
        };
        Self { file, choices }
    }

    fn get(&self, key: &str) -> Option<&str> {
        self.choices.as_ref().ok()?.get(key).map(String::as_str)
    }

    /// The project is gone.
    pub(super) fn forget(&mut self, key: &str) -> Result<()> {
        // One that can't be read is left for the user to look at.
        if self.get(key).is_none() {
            return Ok(());
        }
        self.save(key, None)
    }

    fn save(&mut self, key: &str, model: Option<String>) -> Result<()> {
        let choices = self
            .choices
            .as_mut()
            .ok()
            .context("Couldn’t read saved coordinator models.")?;
        if let Some(model) = model {
            choices.insert(key.to_owned(), model);
        } else if choices.remove(key).is_none() {
            return Ok(());
        }
        self.write()
    }

    pub(super) fn rekey(&mut self, old: &str, key: &str) -> Result<()> {
        if let Ok(choices) = &mut self.choices
            && let Some(model) = choices.remove(old)
        {
            choices.entry(key.to_owned()).or_insert(model);
            self.write()?;
        }
        Ok(())
    }

    fn write(&self) -> Result<()> {
        let choices = self
            .choices
            .as_ref()
            .ok()
            .context("Couldn’t read saved coordinator models.")?;
        write_private(&self.file, &serde_json::to_string(choices)?)
            .context("Couldn’t save the coordinator model on this Mac.")
    }
}

impl Page {
    pub(super) fn first_model<'a>(
        &self,
        app: &'a Main,
        cx: &App,
    ) -> (&'a str, Option<&'static str>) {
        if app.project_models.choices.is_err() {
            return (
                "",
                Some(
                    "Couldn’t read saved coordinator models. Check coordinator-models.json and reopen the app.",
                ),
            );
        }
        let saved = app.project_models.get(&self.key);
        let place = self.store.place;
        let model = saved.unwrap_or_else(|| match place {
            Place::Here => self.store.service.available_model(&app.model),
            Place::Cloud => app.cloud.model_for_cloud(&app.model).unwrap_or_default(),
        });
        (
            model,
            app.coordinator_issue(place, model, saved.is_some(), cx),
        )
    }

    pub(super) fn first_picker(&self, app: &Main, model: &str, cx: &Context<Self>) -> AnyElement {
        let page = cx.weak_entity();
        let place = self.store.place;
        let main = self.main.clone();
        app.coordinator_picker(place, model, self.busy, main, cx, move |model, cx| {
            page.update(cx, |page, cx| page.choose_first(model, cx))
                .ok();
        })
    }

    fn choose_first(&mut self, model: String, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.main
            .update(cx, |app, cx| {
                self.refused = match app.coordinator_issue(self.store.place, &model, true, cx) {
                    Some(issue) => Some(issue.into()),
                    None => app
                        .project_models
                        .save(&self.key, Some(model))
                        .err()
                        .map(|error| format!("{error:#}").into()),
                };
            })
            .ok();
        cx.notify();
    }

    pub(super) fn forget_model(&self, cx: &mut Context<Self>) {
        self.main
            .update(cx, |app, cx| {
                let result = app.project_models.save(&self.key, None);
                if let Err(error) = result {
                    app.error = Some(format!("{error:#}").into());
                    cx.notify();
                }
            })
            .ok();
    }
}

#[cfg(test)]
mod tests {
    use super::DraftModels;

    #[test]
    fn coordinator_drafts_reopen_by_project_and_server_and_follow_the_first_save() {
        let home = tempfile::tempdir().unwrap();
        let open = || DraftModels::open(home.path());
        let mut drafts = open();
        let folder = "here /code/site";
        let project = "here 42";
        let cloud = "https://one.example 42";
        let repo = "https://one.example github.com/acme/web";
        assert_eq!(drafts.get(folder), None);
        drafts.save(folder, Some("claude-test".into())).unwrap();
        drafts.save(repo, Some("copilot/gpt-test".into())).unwrap();
        let mut drafts = open();
        assert_eq!(drafts.get(folder), Some("claude-test"));
        drafts.rekey(folder, project).unwrap();
        drafts.rekey(repo, cloud).unwrap();
        let mut drafts = open();
        assert_eq!(drafts.get(folder), None);
        assert_eq!(drafts.get(repo), None);
        assert_eq!(drafts.get(project), Some("claude-test"));
        assert_eq!(drafts.get(cloud), Some("copilot/gpt-test"));
        assert_eq!(drafts.get("https://two.example 42"), None);
        assert_eq!(drafts.get("here 43"), None);
        drafts.save(folder, Some("gpt-other".into())).unwrap();
        drafts.rekey(folder, project).unwrap();
        assert_eq!(open().get(project), Some("claude-test"));
        drafts.save(project, None).unwrap();
        assert_eq!(open().get(project), None);
        assert_eq!(open().get(cloud), Some("copilot/gpt-test"));
    }
}
