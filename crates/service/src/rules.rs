//! The commands the user always lets run outside the sandbox, by project. They
//! are in our own data, where no command reaches them.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result};
use runner_core::event::Event;
use runner_core::mcp::write_private;
use runner_core::rules::{self, Rule};

use crate::{Service, lock};

type Projects = BTreeMap<PathBuf, Vec<Rule>>;

pub(crate) fn load(file: &Path) -> Result<Projects> {
    match std::fs::read_to_string(file) {
        Ok(text) => serde_json::from_str(&text)
            .with_context(|| format!("could not read {}", file.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Projects::new()),
        Err(error) => Err(error).with_context(|| format!("could not read {}", file.display())),
    }
}

impl Service {
    fn rules_file(&self) -> PathBuf {
        self.0.home.join("commands.json")
    }

    fn all_rules(&self) -> Result<Projects> {
        load(&self.rules_file())
    }

    /// The commands always let run in the project in `folder`, and in every
    /// copy of it.
    pub fn rules(&self, folder: &Path) -> Result<Vec<Rule>> {
        Ok(self.all_rules()?.remove(folder).unwrap_or_default())
    }

    fn change_rules(&self, folder: &Path, change: impl FnOnce(&mut Vec<Rule>)) -> Result<()> {
        static WRITING: Mutex<()> = Mutex::new(());
        let _writing = lock(&WRITING);
        let mut all = self.all_rules()?;
        change(all.entry(folder.to_owned()).or_default());
        all.retain(|_, rules| !rules.is_empty());
        write_private(&self.rules_file(), &serde_json::to_string_pretty(&all)?)
    }

    pub fn add_rules(&self, folder: &Path, new: Vec<Rule>) -> Result<()> {
        self.change_rules(folder, |rules| rules::add(rules, new))
    }

    /// Ask about the commands of `rule` again, from the next turn of each run.
    pub fn remove_rule(&self, folder: &Path, rule: &Rule) -> Result<()> {
        self.change_rules(folder, |rules| rules.retain(|one| one != rule))
    }

    /// Save what the user's "always" to the call `run` asks about stands for.
    /// Without a folder there is no project to save it for: it then covers
    /// that very call, for the rest of the run.
    pub(crate) async fn save_rules(&self, run: &str, call_id: &str) -> Result<()> {
        let events = self.0.db.events(run, 0).await?;
        let run = self.0.db.run(run).await?.context("there is no such run")?;
        let Some(folder) = run.folder() else {
            return Ok(());
        };
        let asks = run.asks.as_deref() == Some(call_id);
        let calls = events.iter().rev().find_map(|(_, event)| match event {
            Event::Assistant { calls, .. } => Some(calls),
            _ => None,
        });
        let call = calls.filter(|_| asks).into_iter().flatten();
        let call = call.into_iter().find(|call| call.id == call_id);
        let Some(new) = call.and_then(rules::always) else {
            return Ok(());
        };
        self.add_rules(folder, new)
    }
}
