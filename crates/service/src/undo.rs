//! Undoing a run's last turns: the conversation goes back to before one of
//! the user's messages, which they get back to send again or change, and the
//! files the run changed since go back to how they were then. What someone
//! else changed meanwhile stays, and so does what Git does not keep and all
//! outside the folder. Until something new is said, it can all be redone.

use std::collections::HashSet;

use anyhow::{Context, Result, ensure};
use runner_core::changes::{self, Changed};
use runner_core::event::{self, Event};
use runner_core::picture::Message;
use runner_core::words::few;

use crate::changes::{diff, keep, names, repo_of, whose};
use crate::db::Snapshot;
use crate::git::{self, Repo, Scratch, git, list, output};
use crate::{Run, Service, Status};

const AT_WORK: &str = "The run is at work again. Wait until it is done, or stop it first.";

/// What undoing from one of the user's messages does.
#[derive(Clone, Debug, PartialEq)]
pub struct Undoing {
    /// The message, numbered as the run's events are.
    pub from: i64,
    /// What it said, to put back in the message box.
    pub message: Message,
    /// Whether the files as they were before it are known, so they can go
    /// back. If not, only the conversation does.
    pub files_kept: bool,
    /// The files that go back.
    pub files: Vec<String>,
    /// Those the run changed that someone else changed too since, which stay.
    pub kept: Vec<String>,
    /// Whether the run ran commands since, whose effects on anything but
    /// these files are not undone.
    pub commands: bool,
    /// How many commits were made since, which stay.
    pub commits: usize,
    /// The commands still running, which go on.
    pub running: Vec<String>,
}

impl Undoing {
    /// What the user is told before, in plain words.
    pub fn told(&self) -> String {
        let mut words = vec![
            "Your message comes back to the box below, and the conversation goes back to before \
             it."
            .to_owned(),
        ];
        words.push(match (self.files_kept, &self.files[..]) {
            (false, _) => "gratefulagents did not keep the files as they were before it, so they \
                           stay as they are now."
                .into(),
            (true, []) => "No file needs to go back.".into(),
            (true, files) => format!(
                "These files go back to how they were before it: {}. Anything you changed in them \
                 while it worked goes back too.",
                few(files)
            ),
        });
        if !self.kept.is_empty() {
            words.push(format!(
                "These stay as they are, as you or another run changed them since: {}.",
                few(&self.kept)
            ));
        }
        if self.commands {
            words.push(
                "What its commands did beyond these files is not undone: packages they installed, \
                 files Git ignores such as builds, and anything outside the folder."
                    .into(),
            );
        }
        match self.commits {
            0 => {}
            1 => words.push(
                "The commit it made stays: the files go back, but the commit is still there."
                    .into(),
            ),
            many => words.push(format!(
                "The {many} commits it made stay: the files go back, but the commits are still \
                 there."
            )),
        }
        if !self.running.is_empty() {
            words.push(format!(
                "What it left running goes on: {}.",
                self.running.join(", ")
            ));
        }
        words.push("You can redo it until you send something new.".into());
        words.join(" ")
    }
}

/// What the user is told of the `files` that [`Service::redo`] left as they
/// are, if any.
pub fn stayed(files: &[String]) -> Option<String> {
    let names = few(files);
    let told = format!("These stayed as they are, as they changed since: {names}.");
    (!files.is_empty()).then_some(told)
}

/// How the files go back.
struct Back {
    repo: Repo,
    /// The tree they go back to.
    before: String,
    files: Vec<Changed>,
    /// The tree they are now, whose new objects are in `scratch`.
    now: String,
    scratch: Scratch,
}

impl Service {
    /// What undoing the run's last turn would do: the user's last message
    /// and all that followed.
    pub async fn undoing(&self, run: &str) -> Result<Undoing> {
        let events = self.all_events(run).await?;
        let from = last_message(&events);
        let from = from.context("Nothing to undo: no message of yours is left.")?;
        Ok(self.plan(run, from, &events).await?.0)
    }

    /// Undo the conversation from the user's message numbered `from`, and
    /// what the run did to its files since. Returns the message.
    pub async fn undo(&self, run: &str, from: i64) -> Result<Message> {
        self.not_at_work(run).await?;
        self.alone_in_folder(run).await?;
        let events = self.all_events(run).await?;
        let (undoing, back) = self.plan(run, from, &events).await?;
        let undone = match &back {
            Some(back) => {
                // So that redoing can bring them back.
                keep(&back.repo, &back.scratch, &back.now).await?;
                Event::Undone {
                    from,
                    files: back.files.iter().map(|file| file.path.clone()).collect(),
                    tree: Some(back.now.clone()),
                }
            }
            None => Event::Undone {
                from,
                files: Vec::new(),
                tree: None,
            },
        };
        let after = [&events[..], std::slice::from_ref(&undone)].concat();
        let marked = self.0.db.mark(
            run,
            std::slice::from_ref(&undone),
            settled(&event::kept(&after)),
        );
        ensure!(marked.await?, AT_WORK);
        self.0.changed(run);
        if let Some(back) = back {
            let files = back.files.iter().map(|file| (&*file.path, file.was));
            self.put_back(&back.repo, &back.before, files).await?;
        }
        Ok(undoing.message)
    }

    /// Bring back what was last undone, if nothing new was said since. The
    /// files that changed since it was undone stay as they are: those are
    /// returned.
    pub async fn redo(&self, run: &str) -> Result<Vec<String>> {
        self.not_at_work(run).await?;
        self.alone_in_folder(run).await?;
        let events = self.all_events(run).await?;
        let undone = event::redoable(&events).map(|at| &events[at]);
        let Some(Event::Undone { from, files, tree }) = undone else {
            anyhow::bail!("Nothing to redo: something new was said since it was undone.");
        };
        let mut back = None;
        let mut stayed = Vec::new();
        if let Some(tree) = tree.as_ref().filter(|_| !files.is_empty()) {
            let (_, repo, snapshots) = self.kept_files_of(run).await?;
            let before = before_message(&snapshots, *from).context("the files were not kept")?;
            let scratch = Scratch::new()?;
            let now = self.files_now(&repo, &scratch).await?;
            // Undoing left them as they were before the message.
            let since: HashSet<String> = names(&repo, &scratch, &before.tree, &now)
                .await
                .into_iter()
                .collect();
            let (changed, go): (Vec<&String>, Vec<&String>) =
                files.iter().partition(|file| since.contains(*file));
            stayed = changed.into_iter().cloned().collect();
            let there: HashSet<String> = in_tree(&repo, tree, &go).await?;
            let go: Vec<(String, bool)> = go
                .into_iter()
                .map(|file| (file.clone(), there.contains(file)))
                .collect();
            back = Some((repo, tree.clone(), go));
        }
        let after = [&events[..], &[Event::Redone]].concat();
        let marked = self
            .0
            .db
            .mark(run, &[Event::Redone], settled(&event::kept(&after)));
        ensure!(marked.await?, AT_WORK);
        self.0.changed(run);
        if let Some((repo, tree, go)) = back {
            let files = go.iter().map(|(file, there)| (file.as_str(), *there));
            self.put_back(&repo, &tree, files).await?;
        }
        Ok(stayed)
    }

    /// What undoing from the message numbered `from` does, and how the files
    /// go back if they can.
    async fn plan(
        &self,
        run: &str,
        from: i64,
        events: &[Event],
    ) -> Result<(Undoing, Option<Back>)> {
        let hidden = event::hidden(events);
        let at = usize::try_from(from - 1)
            .ok()
            .filter(|at| matches!(events.get(*at), Some(Event::User { .. })) && !hidden[*at]);
        let at = at.context("That message is not there to undo any more.")?;
        ensure!(
            !events[at..]
                .iter()
                .any(|event| matches!(event, Event::Moved { .. })),
            "This message was sent before the run moved here, and its files as they were then \
             stayed where it was: it cannot be undone here."
        );
        let Event::User { text, images, .. } = &events[at] else {
            unreachable!("found above");
        };
        let mut pictures = Vec::new();
        for image in images {
            pictures.extend(self.0.db.image(run, &image.id).await?);
        }
        let since = events[at..].iter().zip(&hidden[at..]);
        let commands = since
            .filter(|(_, hidden)| !**hidden)
            .any(|(event, _)| runs_commands(event));
        let running = self.left_running(run).await.ok();
        let mut undoing = Undoing {
            from,
            message: Message {
                text: text.clone(),
                images: pictures,
            },
            files_kept: false,
            files: Vec::new(),
            kept: Vec::new(),
            commands,
            commits: 0,
            running: running.unwrap_or_default(),
        };
        // Without the files as they were, only the conversation goes back.
        let Ok((found, repo, snapshots)) = self.kept_files_of(run).await else {
            return Ok((undoing, None));
        };
        let Some(first) = snapshots.iter().rposition(|snapshot| snapshot.seq < from) else {
            return Ok((undoing, None));
        };
        let before = &snapshots[first];
        let mut there = git(&repo.root);
        if output(there.args(["cat-file", "-e", &before.tree]))
            .await
            .is_err()
        {
            return Ok((undoing, None));
        }
        let scratch = Scratch::new()?;
        let now = self.files_now(&repo, &scratch).await?;
        let changed = diff(&repo, &scratch, &before.tree, &now, None).await?;
        let idle = !self.at_work(run).await?;
        let (own, mut others) = whose(&repo, &scratch, &snapshots[first..], &now, idle).await;
        // Another run at work in the same folder at the same time may have
        // changed them: they stay.
        let alongside = self.alongside(&found, &repo, &scratch, &snapshots[first..], &now);
        others.extend(alongside.await);
        let own = |file: &&Changed| own.contains(&file.path);
        let (kept, files): (Vec<Changed>, Vec<Changed>) = changed
            .files
            .into_iter()
            .filter(|file| own(&file))
            .partition(|file| others.contains(&file.path));
        undoing.files_kept = true;
        undoing.files = files.iter().map(|file| file.path.clone()).collect();
        undoing.kept = kept.into_iter().map(|file| file.path).collect();
        if let (Some(head), Some(now)) = (&before.head, repo.commit("HEAD").await)
            && *head != now
        {
            let mut made = git(&repo.root);
            made.args(["rev-list", "--count", &format!("{head}..{now}")]);
            undoing.commits = git::text(&mut made)
                .await
                .ok()
                .and_then(|count| count.parse().ok())
                .unwrap_or(0);
        }
        let back = Back {
            repo,
            before: before.tree.clone(),
            files,
            now,
            scratch,
        };
        Ok((undoing, Some(back)))
    }

    /// Put `files` of `repo` back as `tree` has them, or delete those it does
    /// not have.
    async fn put_back<'a>(
        &self,
        repo: &Repo,
        tree: &str,
        files: impl Iterator<Item = (&'a str, bool)>,
    ) -> Result<()> {
        let (there, gone): (Vec<_>, Vec<_>) = files.partition(|(_, there)| *there);
        let there: Vec<&str> = there.into_iter().map(|(file, _)| file).collect();
        self.restore(repo, tree, &there).await?;
        for (file, _) in gone {
            changes::remove(&repo.root, file)?;
        }
        Ok(())
    }

    /// The repository of the run's folder, and the moments its files were
    /// kept at.
    async fn kept_files_of(&self, run: &str) -> Result<(Run, Repo, Vec<Snapshot>)> {
        let found = self.0.db.run(run).await?.context("there is no such run")?;
        let repo = repo_of(&found).await?;
        let snapshots = self.0.db.snapshots(run).await?;
        Ok((found, repo, snapshots))
    }

    /// Fails if another run is at work in the folder `run` works in.
    async fn alone_in_folder(&self, run: &str) -> Result<()> {
        let found = self.0.db.run(run).await?.context("there is no such run")?;
        let top = match repo_of(&found).await {
            Ok(repo) => repo.root,
            Err(_) => found.workspace.into(),
        };
        self.alone(run, &top).await
    }

    pub(crate) async fn all_events(&self, run: &str) -> Result<Vec<Event>> {
        self.0.db.run(run).await?.context("there is no such run")?;
        let events = self.0.db.events(run, 0).await?;
        Ok(events.into_iter().map(|(_, event)| event).collect())
    }
}

/// Whether the agent, or a subagent of its, asks in `event` to run commands.
fn runs_commands(event: &Event) -> bool {
    match event {
        Event::Assistant { calls, .. } => calls
            .iter()
            .any(|call| matches!(call.name.as_str(), "shell" | "monitor" | "write_stdin")),
        Event::Subagent { event, .. } => runs_commands(event),
        _ => false,
    }
}

/// The number of the user's last message that is not undone.
fn last_message(events: &[Event]) -> Option<i64> {
    let hidden = event::hidden(events);
    let at = (0..events.len())
        .rev()
        .find(|at| matches!(events[*at], Event::User { .. }) && !hidden[*at])?;
    Some(at as i64 + 1)
}

/// What the files were before the message numbered `from`.
fn before_message(snapshots: &[Snapshot], from: i64) -> Option<&Snapshot> {
    snapshots.iter().rev().find(|snapshot| snapshot.seq < from)
}

/// How the run stands once the conversation is `kept`: as its last turn
/// ended, or stopped if that is not known.
fn settled(kept: &[Event]) -> Status {
    // A command the user stopped since changes nothing about how it ended.
    let last = kept.iter().rev();
    let mut last = last.skip_while(|event| matches!(event, Event::CommandEnded { .. }));
    match last.next() {
        None => Status::Done,
        Some(Event::Finished { outcome }) => Status::from(outcome),
        Some(_) => Status::Stopped,
    }
}

/// Which of `files` are in `tree`.
async fn in_tree(repo: &Repo, tree: &str, files: &[&String]) -> Result<HashSet<String>> {
    if files.is_empty() {
        return Ok(HashSet::new());
    }
    let mut listed = git(&repo.root);
    listed.args(["ls-tree", "-r", "--name-only", "-z", tree]);
    let listed = list(&mut listed).await?;
    let listed = listed
        .into_iter()
        .map(|file| file.to_string_lossy().into_owned());
    let wanted: HashSet<&String> = files.iter().copied().collect();
    Ok(listed.filter(|file| wanted.contains(file)).collect())
}

#[cfg(test)]
mod tests {
    use runner_core::picture::Message;

    use super::Undoing;

    #[test]
    fn undoing_says_what_goes_back_and_what_does_not() {
        let mut undoing = Undoing {
            from: 4,
            message: Message::from("Add two"),
            files_kept: true,
            files: (1..=6).map(|n| format!("f{n}.rs")).collect(),
            kept: vec!["api/main.rs".into()],
            commands: true,
            commits: 1,
            running: vec!["npm run dev".into()],
        };
        let words = undoing.told();
        for said in [
            "comes back to the box",
            "f1.rs, f2.rs, f3.rs, f4.rs and 2 more",
            "Anything you changed in them while it worked goes back too",
            "you or another run changed them since: api/main.rs",
            "packages they installed",
            "The commit it made stays",
            "goes on: npm run dev",
            "redo it until you send something new",
        ] {
            assert!(words.contains(said), "{said}: {words}");
        }
        undoing.files_kept = false;
        undoing.kept.clear();
        (undoing.commands, undoing.commits) = (false, 0);
        undoing.running.clear();
        let words = undoing.told();
        assert!(words.contains("did not keep the files"), "{words}");
        assert!(
            !words.contains("commands") && !words.contains("commit"),
            "{words}"
        );
    }
}
