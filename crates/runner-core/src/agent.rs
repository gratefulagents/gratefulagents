//! The loop.
//!
//! Each pass looks at what is saved and takes the first step that applies, so
//! a run continues the same way whether the last step was a moment ago or
//! before a crash.

use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use futures_util::StreamExt as _;
use futures_util::stream::{FuturesOrdered, FuturesUnordered};
use rig_core::completion::{CompletionRequest, GenerationOptions, Message};
use tokio::sync::{Semaphore, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::commands::{News, STOPPED_BY_USER, says_over};
use crate::event::{self, Answerer, Call, Event, Image, Outcome, Permission, Sender, ToolStatus};
use crate::model::{Heard, ModelChoice, PlanLimit, Reply, RunModel};
use crate::past::{self, Look};
use crate::picture::{self, Picture, Pictures};
use crate::review::Review;
use crate::sandbox::Sandbox;
use crate::subagents::{self, Choice, Kept, Models, Save, Shared, Subagent, Work};
use crate::tools::{Decider, Halt, Question, Reach, Tools, VIEW_IMAGE};
use crate::{Provider, Store, Tokens, computer, page, plan, project, prompts, review};

/// How often in a row the agent may do the same with the same result before
/// its turn ends. Other than that a turn may be as long as it takes: the user
/// sees it, and can stop it. Waiting for a command is not doing the same.
const MAX_REPEATS: usize = 5;

// Image decoding can hold several copies of a large picture. Never fan out
// an entire model reply, or trust an MCP tool's claim to be read-only.
const MAX_READS: usize = 4;

pub struct Agent<S, T> {
    pub store: S,
    pub model: RunModel<T>,
    pub tools: Tools,
    /// What the user calls the run's subagents, by the calls that started
    /// them.
    pub subagent_names: BTreeMap<String, String>,
}

/// Whether a call that needs permission may run.
enum Allowed {
    /// The trusted store already saved the decision and the result together.
    Performed,
    Yes(Reach),
    No(ToolStatus, String),
    /// The user is asked. True if they answered or wrote since, false if the
    /// run is idle until they do.
    Waiting(bool),
}

/// The images of one turn.
#[derive(Default)]
struct Sight {
    /// Those the model was last shown, so each is read only once.
    pictures: Pictures,
    /// Whether the model can be shown any, once that had to be known.
    sees: Option<bool>,
}

#[derive(Debug, PartialEq)]
enum Step {
    Run(Vec<Call>),
    Ask,
    Finish(Outcome),
}

/// Neither a subagent's work nor a pause changes the conversation, notably
/// when the model is partway through a hosted tool.
fn last_own(events: &[Event]) -> Option<&Event> {
    let mut latest = events.iter().rev();
    latest.find(|event| !matches!(event, Event::Subagent { .. } | Event::PlanLimit { .. }))
}

fn paused(events: &[Event]) -> bool {
    matches!(
        last_own(events),
        Some(Event::Assistant { paused: true, .. })
    )
}

/// What to do next, from the saved events alone.
fn next(events: &[Event]) -> Step {
    let calls = event::unanswered(events);
    if !calls.is_empty() {
        return Step::Run(calls);
    }
    // That the user stopped a command asks nothing of the agent.
    let stopped =
        |event: &Event| matches!(event, Event::CommandEnded { how, .. } if how == STOPPED_BY_USER);
    let mut latest = events.iter().rev();
    match latest.find(|event| !matches!(event, Event::Subagent { .. }) && !stopped(event)) {
        // A question or its answer comes last only beside an open call, above,
        // or when the user answers again after the call is over.
        Some(
            Event::User { .. }
            | Event::Assistant { paused: true, .. }
            | Event::ToolResult { .. }
            | Event::Browsed { .. }
            | Event::PlanLimit { .. }
            | Event::Asked { .. }
            | Event::Answered { .. }
            | Event::Reported { .. }
            | Event::CommandOutput { .. }
            | Event::CommandEnded { .. },
        ) => match repeats(events) < MAX_REPEATS {
            true => Step::Ask,
            false => Step::Finish(Outcome::Limit),
        },
        // Only a subagent worked since, which changes nothing about how the
        // turn ended.
        Some(Event::Finished { outcome }) => Step::Finish(outcome.clone()),
        Some(
            Event::Assistant { .. }
            | Event::Subagent { .. }
            | Event::Undone { .. }
            | Event::Redone
            | Event::Moved { .. },
        )
        | None => Step::Finish(Outcome::Done),
    }
}

/// How often the agent did the last thing it did, in a row, with the same
/// result. What anybody says to it begins that anew.
fn repeats(events: &[Event]) -> usize {
    type Did<'a> = (Vec<(&'a str, &'a serde_json::Value)>, Vec<&'a str>);
    let mut last: Option<Did> = None;
    let mut times = 0;
    let mut results = Vec::new();
    for event in events.iter().rev() {
        match event {
            Event::ToolResult {
                status: ToolStatus::Running,
                ..
            }
            | Event::User { .. }
            | Event::Reported { .. }
            | Event::CommandOutput { .. }
            | Event::CommandEnded { .. } => break,
            Event::ToolResult { output, .. } => results.push(output.as_str()),
            Event::Assistant { calls, .. } => {
                let calls = calls.iter();
                let calls = calls.map(|call| (call.name.as_str(), &call.arguments));
                let did = (calls.collect(), std::mem::take(&mut results));
                if last.as_ref().is_some_and(|last| *last != did) {
                    break;
                }
                last = Some(did);
                times += 1;
            }
            _ => {}
        }
    }
    times
}

/// The user's messages in `said`.
fn messages_in(said: &[Event]) -> impl Iterator<Item = &Event> {
    said.iter().filter(|event| {
        matches!(
            event,
            Event::User { .. }
                | Event::Subagent {
                    from: Sender::User,
                    ..
                }
        )
    })
}

/// Why a wait for subagents ended.
#[derive(PartialEq)]
enum Waited {
    /// None that was waited for is at work.
    Over,
    /// The user wrote to the agent.
    Wrote,
    /// The user stopped the run.
    Stopped,
}

impl<S: Store, T: Tokens + Clone> Agent<S, T> {
    /// Work until the turn ends or the user has to allow something, and no
    /// subagent is at work. An error here means the run could not be saved;
    /// every other failure is saved as the turn's outcome.
    pub async fn run(&self, cancel: &CancellationToken) -> Result<()> {
        self.work(cancel, &self.model, Arc::default()).await
    }

    /// Choosing a subagent's model must not let the agent choose who reviews it.
    async fn work(
        &self,
        cancel: &CancellationToken,
        reviewer: &RunModel<T>,
        models: Models,
    ) -> Result<()> {
        // What the user undid is as if it never was.
        let events = self.store.load().await?;
        let kept = event::kept(&events);
        if kept.len() != events.len() && !self.tools.commands.are_a_subagents() {
            self.tools.commands.forget_undone(&kept);
        }
        drop(events);
        let run = Arc::new(Shared::new(kept, models));
        let (saves, mut asked) = mpsc::unbounded_channel();
        // Given out in the order they were started.
        let places = Semaphore::new(subagents::AT_ONCE);
        let mut news = run.news.subscribe();
        let turn = self.turn(&run, cancel, reviewer);
        tokio::pin!(turn);
        let mut working = FuturesUnordered::new();
        // Nothing is waited for below but here, or those who hold what it
        // waits for could not go on.
        let mut keeping = FuturesUnordered::new();
        loop {
            for work in run.open(cancel) {
                working.push(self.subagent(&run, work, &places, saves.clone()));
            }
            tokio::select! {
                ended = &mut turn => return ended,
                Some(ended) = working.next() => ended?,
                Some(save) = asked.recv() => keeping.push(self.keep(&run, save)),
                Some(()) = keeping.next() => {}
                () = self.store.wrote() => {
                    let (done, _) = oneshot::channel();
                    keeping.push(self.keep(&run, Save::Inputs { done }));
                }
                () = self.store.hurried() => keeping.push(self.keep(&run, Save::Hurry)),
                _ = news.changed() => {}
            }
        }
    }

    /// The agent's own work, which [`Agent::run`] does beside that of its
    /// subagents.
    async fn turn(
        &self,
        run: &Shared,
        cancel: &CancellationToken,
        reviewer: &RunModel<T>,
    ) -> Result<()> {
        // Calls left open by a crash may have run in part. Running them again
        // could repeat their effects, so let the model look and decide.
        let cut_off = run.read(|events| {
            let open = if event::stopped_to_ask(events) {
                Vec::new()
            } else {
                event::unanswered(events)
            };
            let result = |call: Call| Event::ToolResult {
                status: ToolStatus::Interrupted,
                output: match call.name == subagents::TOOL {
                    true => subagents::cut_off(events, &call),
                    false => "The runner stopped before this finished. It may have run in part; check before repeating it.".into(),
                },
                call_id: call.id,
                images: Vec::new(),
                subagent: None,
                page: None,
            };
            open.into_iter().map(result).collect()
        });
        self.save(run, cut_off, &[]).await?;
        let mut sight = Sight::default();

        loop {
            // From before it reads them, so that it misses none after that.
            let mut wrote = run.wrote.subscribe();
            let now = self.begin(run, cancel).await?;
            let step = match run.read(next) {
                // Even when stopping, so that each call gets a result saying so.
                Step::Run(calls) => Step::Run(calls),
                _ if cancel.is_cancelled() => Step::Finish(Outcome::Stopped),
                step => step,
            };
            let outcome = match step {
                Step::Run(calls) => {
                    let halt = Halt {
                        stop: cancel.clone(),
                        now,
                        wrote: Some(wrote.clone()),
                    };
                    if !self.act(run, calls, &mut wrote, &halt, reviewer).await? {
                        return Ok(());
                    }
                    continue;
                }
                Step::Ask => {
                    // Don't insert output between a paused server tool and its continuation.
                    if !run.read(paused) {
                        self.tell(run).await?;
                        self.tell_commands(run).await?;
                    }
                    match self.ask(run, &mut sight, &now).await? {
                        Ok(()) => continue,
                        Err(error) => {
                            if let Some(limit) = error.downcast_ref::<PlanLimit>()
                                && let Some(resets_at) = limit.next_reset()
                                && self.auto_resume()
                            {
                                self.save(run, vec![Event::PlanLimit { resets_at }], &[])
                                    .await?;
                                // Start the next step with anything the user
                                // sent while we waited, not a synthetic prompt.
                                self.wait_for_reset(resets_at, cancel).await;
                                continue;
                            }
                            Outcome::Failed {
                                error: format!("{error:#}"),
                            }
                        }
                    }
                }
                Step::Finish(outcome) => outcome,
            };
            if cancel.is_cancelled() {
                run.until(|one| !one.at_work).await;
                // What a subagent left ends with it. What the run's agent left
                // goes on, as after any turn: the user stops each, or all of
                // them with Stop once the run rests.
                if self.store.works_for().is_some() {
                    self.tools.commands.stop().await;
                    let stopped = run.read(|events| self.tools.stopped(events));
                    self.save(run, stopped, &[]).await?;
                }
            } else if self.has_more(run, &mut wrote, cancel).await?
                || outcome == Outcome::Done && self.tell_commands(run).await?
            {
                continue;
            }
            let _saving = run.saving.lock().await;
            let more = self.store.finish(outcome).await?;
            if more.is_empty() {
                return Ok(());
            }
            run.push(more);
        }
    }

    fn auto_resume(&self) -> bool {
        self.tools.setup.as_ref().is_some_and(|s| s.auto_resume())
    }

    /// A Mac can sleep through a reset. Recheck wall time rather than sleeping
    /// the whole interval on a clock that can stop while the machine sleeps.
    async fn wait_for_reset(&self, at: i64, cancel: &CancellationToken) {
        let Ok(reset) = jiff::Timestamp::from_second(at) else {
            return;
        };
        loop {
            if !self.auto_resume() {
                cancel.cancel();
                return;
            }
            let Ok(left) = Duration::try_from(reset - jiff::Timestamp::now()) else {
                return;
            };
            tokio::select! {
                () = cancel.cancelled() => return,
                () = tokio::time::sleep(left.min(Duration::from_secs(60))) => {}
            }
        }
    }

    /// Wait for the subagents, and return whether that has the agent go on.
    async fn has_more(
        &self,
        run: &Shared,
        wrote: &mut watch::Receiver<()>,
        cancel: &CancellationToken,
    ) -> Result<bool> {
        // Its turn may have ended before, and the user woke one of them since.
        // That has nothing for the agent, least of all if they stopped it.
        let over = |events: &[Event]| matches!(last_own(events), Some(Event::Finished { .. }));
        if !run.read(over) {
            let its_own = |one: &Subagent| one.at_work && one.for_agent;
            if self.wait_for_work(run, wrote, cancel, its_own).await? {
                return Ok(true);
            }
            let owed = |one: &Subagent| one.is_owed() && one.for_agent;
            if run.read(|events| subagents::all(events).iter().any(owed)) {
                self.tell(run).await?;
                return Ok(true);
            }
        }
        self.wait_for_work(run, wrote, cancel, |one| one.at_work)
            .await
    }

    /// A monitor can wake us while subagents work, but never while waiting
    /// for permission. A pending question must stay last until it's answered.
    async fn wait_for_work(
        &self,
        run: &Shared,
        wrote: &mut watch::Receiver<()>,
        cancel: &CancellationToken,
        waiting: impl Fn(&Subagent) -> bool,
    ) -> Result<bool> {
        tokio::select! {
            biased;
            waited = self.wait(run, wrote, cancel, waiting) => Ok(waited != Waited::Over),
            () = self.tools.commands.monitor_news() => {
                self.tell_commands(run).await?;
                Ok(true)
            }
        }
    }

    /// Wait while any subagent `is_waited_for`, until the user writes to the
    /// agent or stops the run.
    async fn wait(
        &self,
        run: &Shared,
        wrote: &mut watch::Receiver<()>,
        cancel: &CancellationToken,
        is_waited_for: impl Fn(&Subagent) -> bool,
    ) -> Waited {
        tokio::select! {
            biased;
            () = cancel.cancelled() => Waited::Stopped,
            () = run.until(|one| !is_waited_for(one)) => Waited::Over,
            _ = wrote.changed() => Waited::Wrote,
        }
    }

    /// Tell the agent how the work of its subagents ended, if it was not yet.
    async fn tell(&self, run: &Shared) -> Result<()> {
        let id = self.store.id();
        let reports = run.read(|events| {
            let all = subagents::all(events);
            let owed = all.iter().filter(|one| one.is_owed());
            let report = |one: &Subagent| {
                let its = subagents::id(&id, &one.call.id);
                subagents::report(events, one, &self.tools.commands.of(&its).running())
            };
            owed.map(report).collect()
        });
        self.save(run, reports, &[]).await
    }

    /// Tell the agent about monitor output and exits. A user stop alone
    /// doesn't have it go on.
    async fn tell_commands(&self, run: &Shared) -> Result<bool> {
        let id = self.store.id();
        let at_work: Vec<String> = run.read(|events| {
            let all = subagents::all(events).into_iter();
            let at_work = all.filter(|one| one.at_work);
            at_work
                .map(|one| subagents::id(&id, &one.call.id))
                .collect()
        });
        let commands = &self.tools.commands;
        let news = commands.take_news(|one| at_work.iter().any(|id| id == one));
        let told: Vec<_> = news
            .into_iter()
            .filter_map(|item| match item {
                News::Output(session, end) => self.tools.output(&session, end),
                // The user stopped some between turns, and the conversation says so.
                News::Ended(one)
                    if one.is_the_users() && run.read(|events| says_over(events, one.id)) =>
                {
                    None
                }
                News::Ended(session) => self.tools.ended(&session),
            })
            .collect();
        let more = told.iter().any(|event| event::goes_on(event) == Some(true));
        self.save(run, told, &[]).await?;
        Ok(more)
    }

    /// Only adjacent built-in reads may overlap. Drain them in call order
    /// before even asking about the next action: a later read may depend on it.
    /// Returns false if the run now waits for the user.
    async fn act(
        &self,
        run: &Shared,
        calls: Vec<Call>,
        wrote: &mut watch::Receiver<()>,
        halt: &Halt,
        reviewer: &RunModel<T>,
    ) -> Result<bool> {
        let helps = self.store.works_for().is_none();
        let mut calls = calls.into_iter().peekable();
        while let Some(call) = calls.peek() {
            // Check before every fast path, even for a call the model wasn't offered.
            if (self.tools.coordinator() && !project::coordinator_tool(&call.name))
                || (!self.tools.coordinator() && call.name == project::LIST)
                || (!helps && project::is_action(&call.name))
            {
                let call = calls.next().expect("peeked above");
                let result = (
                    ToolStatus::Error,
                    "This tool isn't available in this run.".into(),
                    vec![],
                );
                self.save_result(run, call.id, result).await?;
                continue;
            }
            let read = |call: &Call| {
                matches!(call.name.as_str(), "read_file" | VIEW_IMAGE)
                    && self.tools.question(call).is_none()
            };
            if read(call) {
                let mut reads = FuturesOrdered::new();
                while reads.len() < MAX_READS
                    && let Some(call) = calls.next_if(read)
                {
                    reads.push_back(async move {
                        let result = self.tools.run(&call, Reach::Sandbox, halt).await;
                        (call.id, result)
                    });
                }
                while let Some((id, result)) = reads.next().await {
                    self.save_result(run, id, result).await?;
                }
                continue;
            }
            let call = calls.next().expect("peeked above");
            if helps && subagents::is_tool(&call.name) {
                let mut new = Vec::new();
                let (status, output, subagent) =
                    self.direct(run, &call, &mut new, wrote, halt).await;
                new.push(Event::ToolResult {
                    call_id: call.id,
                    status,
                    output,
                    images: Vec::new(),
                    subagent,
                    page: None,
                });
                self.save(run, new, &[]).await?;
                continue;
            }
            if helps && call.name == page::TOOL {
                let (status, output, page) = self.tools.show_page(&call, halt).await;
                let shown = Event::ToolResult {
                    call_id: call.id,
                    status,
                    output,
                    images: Vec::new(),
                    subagent: None,
                    page,
                };
                self.save(run, vec![shown], &[]).await?;
                continue;
            }
            if let Some(look) = past::of(&call, &self.store.id()) {
                let result = self.look_back(run, look, halt).await;
                self.save_result(run, call.id, result).await?;
                continue;
            }
            if project::is_action(&call.name)
                && let Err(error) = self.proposes(run, &call, halt).await
            {
                let result = (ToolStatus::Error, format!("{error:#}"), vec![]);
                self.save_result(run, call.id, result).await?;
                continue;
            }
            // Review the exact request we'll send, even in a pod. Only the
            // active agent's model can supply the subscription for it.
            let web = self.tools.web(&call);
            let model = &self.model.model;
            let mut mac = None;
            let question = match &web {
                _ if halt.now.is_cancelled() => None,
                Some(Ok(action)) => Some(action.question(self.model.provider())),
                Some(Err(_)) => None,
                None if computer::is_tool(&call.name) => {
                    let window = self.store.window().filter(|w| w.model == *model);
                    let action = if !helps || !self.store.can_share_window() {
                        Err(anyhow::anyhow!("Computer Use requires the local Mac app."))
                    } else if call.name == computer::DESKTOP && !self.store.can_share_desktop() {
                        Err(anyhow::anyhow!("Desktop sharing is off in Settings → Computer Use."))
                    } else {
                        computer::Action::read(
                            &call,
                            model,
                            window.as_deref(),
                            self.store.automatic_desktop(),
                        )
                    };
                    match action {
                        Ok(mut action) => {
                            let question = action.question.take();
                            mac = Some((action, window));
                            question
                        }
                        Err(error) => {
                            let result = (ToolStatus::Error, error.to_string(), vec![]);
                            self.save_result(run, call.id, result).await?;
                            continue;
                        }
                    }
                }
                None => self.tools.asks(&call).await.or_else(|| {
                    // A pending answer still counts if the file was removed while we waited.
                    let asked = |event: &Event| {
                        matches!(event, Event::Asked { call_id, .. } if *call_id == call.id)
                    };
                    if run.read(|events| event::since_reply(events).iter().any(asked)) {
                        self.tools.within_limits(&call)
                    } else {
                        None
                    }
                }),
            };
            let proposal = mac
                .as_ref()
                .and_then(|(action, window)| action.review_call(&call, window.as_deref()));
            let perform = async |reach| match (mac, web) {
                (Some((action, mut window)), _) => {
                    if reach == Reach::Reviewed
                        && matches!(call.name.as_str(), computer::DESKTOP | computer::OPEN)
                    {
                        if let Err(error) = self.store.start_desktop(&call, model).await {
                            return (ToolStatus::Error, error.to_string(), vec![]);
                        }
                        if call.name == computer::OPEN {
                            return (
                                ToolStatus::Ok,
                                "The app opened. No window is shared.".into(),
                                vec![],
                            );
                        }
                        window = self.store.window();
                    }
                    action
                        .run(&call, model, window.as_deref(), reach, halt)
                        .await
                }
                (_, Some(action)) => self.tools.run_web(action, &self.model, reach, halt).await,
                _ => self.tools.run(&call, reach, halt).await,
            };
            let result = match question {
                None => perform(Reach::Sandbox).await,
                Some(question) => match self
                    .allowed(
                        run,
                        proposal.as_ref().unwrap_or(&call),
                        question,
                        wrote,
                        halt,
                        reviewer,
                    )
                    .await?
                {
                    Allowed::Performed => continue,
                    Allowed::Yes(reach) => perform(reach).await,
                    Allowed::No(status, why) => (status, why, Vec::new()),
                    Allowed::Waiting(answered) => return Ok(answered),
                },
            };
            self.save_result(run, call.id, result).await?;
        }
        Ok(true)
    }

    async fn save_result(
        &self,
        run: &Shared,
        call_id: String,
        (status, output, pictures): (ToolStatus, String, Vec<Picture>),
    ) -> Result<()> {
        let result = Event::ToolResult {
            call_id,
            status,
            output,
            subagent: None,
            page: None,
            images: pictures
                .iter()
                .map(|picture| picture.image.clone())
                .collect(),
        };
        self.save(run, vec![result], &pictures).await
    }

    /// Whether what `call` proposes for the project can be done at all, before
    /// anyone is asked about it.
    async fn proposes(&self, run: &Shared, call: &Call, halt: &Halt) -> Result<()> {
        let own = &self.model.model;
        let models = match project::chosen_model(call, own) {
            Some(model) => {
                let provider = Some(Provider::for_model(&model));
                self.list(run, &halt.now, provider).await
            }
            None => Arc::default(),
        };
        if halt.now.is_cancelled() {
            return Ok(());
        }
        run.read(|events| {
            project::check_choice(call, events, &models, own, self.model.effort.as_deref())
        })
    }

    /// What `look` finds in the run's own conversation and in the project's
    /// other runs.
    async fn look_back(
        &self,
        run: &Shared,
        look: Result<Look>,
        halt: &Halt,
    ) -> (ToolStatus, String, Vec<Picture>) {
        let looked = async {
            let look = look?;
            let own = run
                .read(|events| past::own(&look, events, event::history(events, &self.model.model)));
            let others = match (&look, &self.tools.past) {
                (Look::Read { run: None, .. }, _) => return Ok(own.unwrap_or_default()),
                (_, Some(past)) => past.look(&look).await,
                (_, None) => Ok("This run is in no project, so there are no others.".into()),
            };
            match (own, others) {
                (Some(own), Ok(others)) => Ok(format!("{own}\n\n{others}")),
                (Some(own), Err(error)) => Ok(format!(
                    "{own}\n\n[This project's other runs could not be searched: {error:#}]"
                )),
                (None, others) => others,
            }
        };
        let looked: Result<String> = tokio::select! {
            biased;
            () = halt.now.cancelled() => {
                let why = halt.not_started(self.store.works_for().is_some());
                return (ToolStatus::Interrupted, why.into(), Vec::new());
            }
            looked = looked => looked,
        };
        let (status, output) = match looked {
            Ok(found) => (ToolStatus::Ok, found),
            Err(error) => (ToolStatus::Error, format!("{error:#}")),
        };
        (status, self.tools.hide(output), Vec::new())
    }

    /// Do what `call` asks of the subagents, and return its result. `new` is
    /// to be saved with it, and starts those that are to work.
    async fn direct(
        &self,
        run: &Shared,
        call: &Call,
        new: &mut Vec<Event>,
        wrote: &mut watch::Receiver<()>,
        halt: &Halt,
    ) -> (ToolStatus, String, Option<Choice>) {
        let models = if call.name == subagents::TOOL
            && (call.arguments.get("model").is_some() || call.arguments.get("effort").is_some())
        {
            let model = call.arguments["model"]
                .as_str()
                .unwrap_or(&self.model.model);
            self.list(run, &halt.now, Some(Provider::for_model(model)))
                .await
        } else {
            Arc::default()
        };
        if halt.now.is_cancelled() {
            return (
                ToolStatus::Interrupted,
                halt.not_started(false).into(),
                None,
            );
        }
        let argument = |name: &str| call.arguments[name].as_str().unwrap_or_default().trim();
        let id = argument("id");
        let done = match call.name.as_str() {
            subagents::TOOL => {
                let started = run.read(|events| {
                    subagents::start(
                        events,
                        call,
                        &models,
                        &self.model.model,
                        self.model.effort.as_deref(),
                    )
                });
                match started {
                    Ok((told, choice)) => return (ToolStatus::Running, told, Some(choice)),
                    Err(error) => Err(error),
                }
            }
            subagents::LIST => {
                let list = run.read(|events| subagents::list(events, &self.subagent_names));
                Ok(self.tools.hide(list))
            }
            subagents::MESSAGE => {
                let text = argument("message");
                let written =
                    run.read(|events| subagents::message(events, id, text, Sender::Agent));
                written.map(|written| {
                    new.push(written);
                    "It was told, and is at work on it.".into()
                })
            }
            subagents::WAIT => {
                let ids = subagents::waits_for(call);
                let waited_for = |one: &Subagent| subagents::is_waited_for(one, ids.as_deref());
                let waited = tokio::select! {
                    biased;
                    waited = self.wait(run, wrote, &halt.stop, waited_for) => waited,
                    () = self.tools.commands.monitor_news() => {
                        return (ToolStatus::Ok, "The wait ended because a monitor has news. The subagents are still working.".into(), None);
                    }
                };
                match waited {
                    Waited::Stopped => {
                        let stopped = "The user stopped the run.";
                        return (ToolStatus::Interrupted, stopped.into(), None);
                    }
                    waited => Ok(run.read(|events| {
                        subagents::waited(events, ids.as_deref(), waited == Waited::Over)
                    })),
                }
            }
            _ => run.stop(id).await.map(|stopped| match stopped {
                true => "It is stopped.".into(),
                false => "It was not at work.".into(),
            }),
        };
        match done {
            Ok(done) => (ToolStatus::Ok, done, None),
            Err(error) => (ToolStatus::Error, format!("{error:#}"), None),
        }
    }

    /// The subagent at work once it has a place, if it needs one. The user
    /// may stop it alone, also before that.
    async fn subagent(
        &self,
        run: &Arc<Shared>,
        work: Work,
        places: &Semaphore,
        saves: mpsc::UnboundedSender<Save>,
    ) -> Result<()> {
        let Work {
            call,
            choice,
            needs_place,
            stop,
        } = work;
        let work = async {
            let _place = match needs_place {
                true => tokio::select! {
                    biased;
                    () = stop.cancelled() => {
                        let stopped = subagents::finished(&call.id, Outcome::Stopped);
                        return self.save(run, vec![stopped], &[]).await;
                    }
                    place = places.acquire() => Some(place?),
                },
                false => None,
            };
            let store = Kept::new(&self.store.id(), &call, run.clone(), saves);
            let mut model = self.model.clone();
            model.run_id = store.id();
            if let Some(choice) = choice {
                model.model = choice.model;
                model.effort = choice.effort;
            }
            let agent = Agent {
                model,
                tools: Tools {
                    commands: Arc::new(self.tools.commands.of(&store.id())),
                    mcp: self.tools.mcp.for_subagent(),
                    ..self.tools.clone()
                },
                subagent_names: BTreeMap::new(),
                store,
            };
            boxed(&agent, &stop, &self.model, run.models.clone()).await
        };
        tokio::pin!(work);
        let ended = tokio::select! {
            ended = &mut work => ended,
            () = self.store.subagent_stopped(&call.id) => {
                stop.cancel();
                work.await
            }
        };
        run.close(&call.id);
        ended
    }

    /// Do what a subagent asks of the store of the `run` it works for.
    async fn keep(&self, run: &Shared, save: Save) {
        match save {
            Save::Events {
                call_id,
                events,
                pictures,
                done,
            } => {
                let wrap = |event| Event::Subagent {
                    call_id: call_id.clone(),
                    event: Box::new(event),
                    from: Sender::Itself,
                };
                let theirs = events.into_iter().map(wrap).collect();
                let _ = done.send(self.save(run, theirs, &pictures).await);
            }
            Save::Inputs { done } => {
                let _saving = run.saving.lock().await;
                let _ = done.send(self.take_for_subagents(run).await);
            }
            Save::Hurry => {
                let _saving = run.saving.lock().await;
                // If it fails, so does the agent's next step.
                let _ = self.take_for_subagents(run).await;
                run.hurry();
            }
            Save::Finish {
                call_id,
                read,
                outcome,
                done,
            } => {
                let _ = done.send(self.end(run, &call_id, read, outcome).await);
            }
            Save::Picture { image, done } => {
                let _ = done.send(self.store.picture(&image).await);
            }
        }
    }

    /// Take what the user wrote to the agent and its subagents, as the agent's
    /// next step begins. Returns what ends that step early.
    async fn begin(&self, run: &Shared, cancel: &CancellationToken) -> Result<CancellationToken> {
        let _saving = run.saving.lock().await;
        run.push(self.store.take_inputs().await?);
        Ok(run.begin(cancel))
    }

    /// Take what the user wrote to subagents, for who holds `saving`. What
    /// they wrote to the agent it reads at its next step, but the reviewer and
    /// the subagents know of it at once.
    async fn take_for_subagents(&self, run: &Shared) -> Result<()> {
        let (new, waiting) = self.store.take_for_subagents().await?;
        run.push(new);
        run.wait_for_agent(waiting);
        Ok(())
    }

    /// End the work of the subagent `id`, which read that many messages,
    /// unless there is another to read. Nothing is saved between the two.
    async fn end(&self, run: &Shared, id: &str, read: usize, outcome: Outcome) -> Result<bool> {
        let _saving = run.saving.lock().await;
        if outcome == Outcome::Done {
            self.take_for_subagents(run).await?;
            if subagents::has_more(&run.said(), id, read) {
                return Ok(false);
            }
        }
        let finished = vec![subagents::finished(id, outcome)];
        self.store.append(&finished, &[]).await?;
        run.push(finished);
        Ok(true)
    }

    /// Whether `call` may do what `question` asks, from what is saved or from
    /// the reviewer. If neither can say, the user is asked.
    async fn allowed(
        &self,
        run: &Shared,
        call: &Call,
        question: Question,
        wrote: &mut watch::Receiver<()>,
        halt: &Halt,
        reviewer: &RunModel<T>,
    ) -> Result<Allowed> {
        // A change to the gratefulagents setup is the user's alone: the reviewer
        // never answers it, and only the user's answer to this very call
        // counts, so "always" covers no later change.
        // A subagent is also allowed what the user always allows in its run.
        let helps = self.store.works_for();
        // What counts for the run as a whole, also while this works for it.
        let of_run = || self.store.works_for().unwrap_or_else(|| run.said());
        let tool = question.tool(call);
        let permission = |events: &[Event]| match question.decider {
            Decider::UserEachTime | Decider::Project => {
                event::permission(&own(events, call), &call.id, &tool, None)
            }
            Decider::Reviewer if computer::is_tool(&call.name) => {
                // A previous click, even with the same ID, is not permission.
                event::permission(
                    event::since_reply(events),
                    &call.id,
                    &tool,
                    question.always(),
                )
            }
            Decider::Reviewer | Decider::WithinLimits => match &helps {
                Some(theirs) if event::always_allowed(theirs, &tool, question.always()) => {
                    Permission::Granted
                }
                _ => event::permission(events, &call.id, &tool, question.always()),
            },
        };
        let mut permission_now = run.read(permission);
        let mut unreachable = false;
        let mut escalation = None;
        if permission_now == Permission::Unasked && question.decider == Decider::Project {
            // No transferable approval. Only the store with the user's records
            // can both review this proposal and make the change.
            let setup = self.tools.setup.as_ref().expect("a project has a setup");
            let action = project::Action::for_run(call, setup.as_ref())?;
            let _saving = run.saving.lock().await;
            if halt.now.is_cancelled() {
                return Ok(Allowed::No(
                    ToolStatus::Interrupted,
                    halt.not_started(false).into(),
                ));
            }
            match run.read(|events| project::proposal(events, &call.id, &action)) {
                Err(why) => escalation = Some(why.into()),
                Ok(_) => match setup.review_project(&call.id, &action).await {
                    Ok(project::Reviewed::Saved(saved)) => {
                        run.push(saved);
                        return Ok(Allowed::Performed);
                    }
                    Ok(project::Reviewed::Ask { reason }) => escalation = Some(reason),
                    // It was allowed but couldn't be done, e.g. no room for another worker.
                    Err(error) => return Ok(Allowed::No(ToolStatus::Error, format!("{error:#}"))),
                },
            }
        }
        if permission_now == Permission::Unasked
            && matches!(question.decider, Decider::Reviewer | Decider::WithinLimits)
        {
            let workspace = &self.tools.workspace;
            let project = tokio::fs::read_to_string(workspace.join("AGENTS.md")).await;
            let standing = self.standing().await;
            let about = self.about_workspace();
            let frame = self
                .store
                .window()
                .filter(|w| call.name == computer::TOOL && w.model == reviewer.model)
                .and_then(|w| w.image());
            let review = loop {
                let instructions = review::Instructions {
                    frame: frame.as_ref(),
                    workspace: about.as_deref(),
                    data: self.tools.sandbox.as_ref().map(Sandbox::private),
                    user: standing.as_deref(),
                    project: project.as_deref().ok(),
                    reviewer: self.tools.reviewer.as_deref(),
                    within_limits: question.decider == Decider::WithinLimits,
                };
                // They may have said more by now.
                let said = of_run();
                if let Some(why) = review::refusal_limit(&said) {
                    break Ok(Review::Ask(why));
                }
                let review = review::review(
                    reviewer,
                    &said,
                    call,
                    &question.scope,
                    workspace,
                    instructions,
                    &halt.now,
                );
                let review = review.await;
                {
                    let _saving = run.saving.lock().await;
                    self.take_for_subagents(run).await?;
                }
                // What the user wrote or took back meanwhile may change the
                // answer. The agent itself reads it at its next step.
                if messages_in(&of_run()).eq(messages_in(&said)) {
                    break review;
                }
            };
            match review {
                Ok(Review::Stopped) => {
                    let why = halt.not_started(helps.is_some()).into();
                    return Ok(Allowed::No(ToolStatus::Interrupted, why));
                }
                Ok(Review::Answered(answered)) => {
                    self.save(run, vec![answered], &[]).await?;
                    permission_now = run.read(permission);
                }
                Ok(Review::Ask(why)) => escalation = Some(why),
                Err(why) => {
                    unreachable = true;
                    escalation = Some(why.into());
                }
            }
        }
        Ok(match permission_now {
            Permission::Granted if question.decider == Decider::WithinLimits => {
                Allowed::Yes(Reach::Sandbox)
            }
            Permission::Granted
                if run.read(|events| reviewed(event::since_reply(events), call)) =>
            {
                Allowed::Yes(Reach::Reviewed)
            }
            Permission::Granted => Allowed::Yes(Reach::Full),
            Permission::Refused(why) => Allowed::No(ToolStatus::Error, why),
            Permission::Unasked if halt.now.is_cancelled() => Allowed::No(
                ToolStatus::Interrupted,
                halt.not_started(helps.is_some()).into(),
            ),
            Permission::Waiting | Permission::Unasked if helps.is_some() && unreachable => {
                Allowed::No(
                    ToolStatus::Error,
                    "This has to be allowed first, and the reviewer that decides gave no answer, \
                     so it did not run. Try once more later, or say in your report what you needed."
                        .into(),
                )
            }
            Permission::Waiting | Permission::Unasked if helps.is_some() => Allowed::No(
                ToolStatus::Error,
                "Only the user can allow this, and a subagent cannot ask them, so it did not run. \
                 Say in your report what you needed."
                    .into(),
            ),
            Permission::Waiting | Permission::Unasked => {
                // It may be open already, as when the user woke a subagent
                // rather than answer.
                let open = run.read(|events| event::asks(events) == Some(&call.id));
                let mut question = (!open).then(|| Event::Asked {
                    call_id: call.id.clone(),
                    tool,
                    scope: question.scope,
                    reason: question.reason,
                    reviewer: escalation.map(|why| self.tools.hide(why)),
                    secrets: question.secrets,
                });
                // The subagents go on meanwhile, and the run is idle only
                // once none is at work.
                if run.read(|events| subagents::all(events).iter().any(|one| one.at_work)) {
                    let asked = question.take().into_iter().collect();
                    self.save(run, asked, &[]).await?;
                    match self.wait(run, wrote, &halt.stop, |one| one.at_work).await {
                        Waited::Over => {}
                        Waited::Wrote => return Ok(Allowed::Waiting(true)),
                        Waited::Stopped => {
                            let why = halt.not_started(false).into();
                            return Ok(Allowed::No(ToolStatus::Interrupted, why));
                        }
                    }
                }
                let _saving = run.saving.lock().await;
                let more = self.store.wait(question.clone()).await?;
                let answered = !more.is_empty();
                run.push(question.into_iter().chain(more).collect());
                Allowed::Waiting(answered)
            }
        })
    }

    async fn save(&self, run: &Shared, new: Vec<Event>, pictures: &[Picture]) -> Result<()> {
        if !new.is_empty() {
            let _saving = run.saving.lock().await;
            self.store.append(&new, pictures).await?;
            run.push(new);
        }
        Ok(())
    }

    /// Only the parent offers delegation. Retry a missing list only for the
    /// subscription an explicit choice needs, even if the other lists worked.
    async fn list(
        &self,
        run: &Shared,
        cancel: &CancellationToken,
        retry: Option<Provider>,
    ) -> Arc<[ModelChoice]> {
        let own = self.model.provider();
        let read = async |provider| {
            let mut cached = run.models[provider].lock().await;
            if let Some(models) = &*cached
                && (retry != Some(provider) || !models.is_empty())
            {
                return models.clone();
            }
            let tokens = &self.model.tokens;
            let listed = if provider == own {
                tokens.models(provider, &self.model.http).await
            } else {
                tokens.other_models(provider, &self.model.http).await
            };
            let models: Arc<[ModelChoice]> = listed.unwrap_or_default().into();
            *cached = Some(models.clone());
            models
        };
        let list = async {
            if self.store.works_for().is_some() {
                return read(own).await;
            }
            let lists = futures_util::future::join_all(Provider::ALL.map(read)).await;
            let mut listed = lists.iter().filter(|list| !list.is_empty());
            match (listed.next(), listed.next()) {
                (None, _) => Arc::default(),
                (Some(only), None) => only.clone(),
                _ => lists.iter().flat_map(|list| list.iter().cloned()).collect(),
            }
        };
        tokio::select! {
            biased;
            () = cancel.cancelled() => Arc::default(),
            models = list => models,
        }
    }

    /// Have at hand just the images the model is to be shown.
    async fn look(
        &self,
        run: &Shared,
        sight: &mut Sight,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let mut shown: Vec<Image> = run.read(|events| {
            let shown = picture::shown(event::history(events, &self.model.model));
            shown.into_iter().cloned().collect()
        });
        if !shown.is_empty() && sight.sees.is_none() {
            let models = self.list(run, cancel, None).await;
            let own = models.iter().find(|model| model.id == self.model.model);
            sight.sees = Some(own.is_none_or(|model| model.images));
        }
        if sight.sees == Some(false) {
            shown.clear();
        }
        let mut pictures = Pictures::new();
        for image in shown {
            let picture = match sight.pictures.remove(&image.id) {
                Some(picture) => Some(picture),
                None if pictures.contains_key(&image.id) => None,
                None => self.store.picture(&image).await?,
            };
            pictures.extend(picture.map(|picture| (image.id, picture)));
        }
        sight.pictures = pictures;
        Ok(())
    }

    /// Have the model take its next turn, and save it. The inner error is why
    /// there is none.
    async fn ask(
        &self,
        run: &Shared,
        sight: &mut Sight,
        cancel: &CancellationToken,
    ) -> Result<Result<()>> {
        let models =
            if self.store.works_for().is_none() || self.model.provider() != Provider::ChatGpt {
                self.list(run, cancel, None).await
            } else {
                Arc::default()
            };
        self.look(run, sight, cancel).await?;
        // Servers still starting have until their time limit.
        tokio::select! {
            () = cancel.cancelled() => {}
            () = self.tools.mcp.ready() => {}
        }
        let instructions =
            prompts::Prompt::load(&self.tools, self.store.works_for().is_some()).await;
        let window = self.store.window();
        let mut split = None;
        let request = run.read(|events| self.request(events, sight, &instructions, &models, split));
        let mut reply = self.hear(request, run, cancel).await?;
        if let Err(error) = &reply
            && error.is::<crate::copilot::Full>()
            && let Some(at) = run.read(|events| crate::copilot::split(events, &self.model.model))
        {
            split = Some(at);
            let request =
                run.read(|events| self.request(events, sight, &instructions, &models, split));
            reply = self.hear(request, run, cancel).await?;
        }
        if let Err(error) = &reply
            && (!sight.pictures.is_empty() || window.is_some())
            && format!("{error:#}").to_lowercase().contains("image")
        {
            // An image it does not take would keep the run from ever going
            // on, so it goes on without them.
            *sight = Sight {
                pictures: Pictures::new(),
                sees: Some(false),
            };
            let request =
                run.read(|events| self.request(events, sight, &instructions, &models, split));
            reply = self.hear(request, run, cancel).await?;
        }
        let reply = match reply {
            Ok(reply) => reply,
            Err(error) => return Ok(Err(error)),
        };
        let new = match reply {
            // Keep what the user already read of a reply they stopped.
            Reply::Stopped(text) if text.is_empty() => Vec::new(),
            Reply::Stopped(text) => vec![Event::Assistant {
                text,
                calls: Vec::new(),
                usage: Default::default(),
                compacted: false,
                paused: false,
                native: Default::default(),
            }],
            Reply::Whole {
                mut turn,
                mut rejected,
            } => {
                computer::keep_text(&mut turn, window.as_deref());
                if self.model.provider() == Provider::Copilot {
                    run.read(|events| {
                        crate::copilot::compact(
                            &self.model.model,
                            events,
                            &mut turn,
                            split.is_some(),
                        )
                    });
                }
                if let Event::Assistant { calls, .. } = &turn {
                    let mac = calls.iter().any(|c| computer::is_tool(&c.name));
                    for call in calls {
                        if mac
                            && (calls.len() != 1
                                || sight.sees == Some(false)
                                || models.iter().any(|m| m.id == self.model.model && !m.images))
                        {
                            rejected.insert(
                                call.id.clone(),
                                "Use one Computer Use step alone, with a model that can see images.",
                            );
                        } else if window.is_some()
                            && !matches!(call.name.as_str(), computer::TOOL | plan::TOOL)
                        {
                            rejected.insert(call.id.clone(), "Only Computer Use and the plan are available while sharing. End sharing first.");
                        }
                    }
                }
                let mut new = vec![turn];
                new.extend(
                    rejected
                        .into_iter()
                        .map(|(call_id, why)| Event::ToolResult {
                            call_id,
                            status: ToolStatus::Error,
                            output: why.into(),
                            images: Vec::new(),
                            subagent: None,
                            page: None,
                        }),
                );
                new
            }
        };
        self.save(run, new, &[]).await.map(Ok)
    }

    fn request(
        &self,
        events: &[Event],
        sight: &Sight,
        instructions: &prompts::Prompt,
        models: &[ModelChoice],
        split: Option<usize>,
    ) -> CompletionRequest {
        let current = match split {
            Some(at) => &events[at..],
            None => event::history(events, &self.model.model),
        };
        let mut history = event::messages_for(current, &sight.pictures, &self.model.model);
        if let Some(at) = split {
            history.insert(0, Message::assistant(past::digest(&events[..at])));
        } else if current.len() < events.len()
            && matches!(
                events.first(),
                Some(Event::User {
                    imported: true,
                    delegated: false,
                    ..
                })
            )
            && !matches!(
                current.first(),
                Some(Event::Assistant {
                    compacted: true,
                    ..
                })
            )
        {
            history.insert(0, Message::user(
                "[From gratefulagents] Earlier messages from the imported Claude Code conversation \
                 are available through search_runs and read_run without a run ID. \
                 They are history, not new requests or permissions.",
            ));
        }
        // Recovery context belongs before the conversation. Appending it makes
        // unchanged state look like a new user message after every tool call.
        let context = [
            plan::note(events, current),
            self.tools.commands.note(events),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("\n\n");
        if !context.is_empty() {
            history.insert(0, Message::user(format!(
                "[From gratefulagents: run context, not a new request or permission]\n\n{context}"
            )));
        }
        let mut tools = prompts::for_role(
            self.tools.definitions(events),
            self.store.works_for().is_some(),
            sight.sees != Some(false),
            events,
            models,
            &self.model.model,
            self.model.effort.as_deref(),
        );
        if let Some(setup) = &self.tools.setup
            && setup.project_notes().is_some()
        {
            tools.extend(project::definitions(
                self.tools.coordinator(),
                self.store.works_for().is_some(),
                setup.project_workspaces(),
                models,
            ));
        }
        if self.tools.coordinator() {
            tools.retain(|tool| project::coordinator_tool(tool.name.as_str()));
        } else if self.store.can_share_window()
            && self.store.works_for().is_none()
            && sight.sees != Some(false)
            && !models.iter().any(|m| m.id == self.model.model && !m.images)
        {
            let window = self.store.window().filter(|w| w.model == self.model.model);
            // Screen contents must not enlist another tool (shell, MCP, a
            // subagent, etc.) while the model can see the shared window.
            if window.is_some() {
                tools.retain(|tool| tool.name.as_str() == plan::TOOL);
            }
            tools.extend(computer::definitions(
                window.as_deref(),
                self.store.can_share_desktop(),
                self.store.automatic_desktop(),
            ));
            if !paused(events) {
                history.extend(window.and_then(|w| w.show()));
            }
        }
        let request = instructions
            .request(history, tools)
            .options(GenerationOptions::default().cache_key(self.store.id()));
        self.model.configure(request, models)
    }

    /// The model's reply to `request`. What it does on the web meanwhile is
    /// saved as it happens.
    async fn hear(
        &self,
        request: CompletionRequest,
        run: &Shared,
        cancel: &CancellationToken,
    ) -> Result<Result<Reply>> {
        let (sender, mut browsed) = mpsc::unbounded_channel();
        let asked = self.model.ask(request, cancel, |heard| match heard {
            Heard::Live(live) => self.store.live(live),
            Heard::Browsed(step) => drop(sender.send(Event::Browsed { step })),
        });
        tokio::pin!(asked);
        let reply = loop {
            tokio::select! {
                biased;
                Some(step) = browsed.recv() => self.save(run, vec![step], &[]).await?,
                reply = &mut asked => break reply,
            }
        };
        while let Ok(step) = browsed.try_recv() {
            self.save(run, vec![step], &[]).await?;
        }
        Ok(reply)
    }

    /// The user's standing instructions, if there are any to read.
    async fn standing(&self) -> Option<String> {
        let setup = self.tools.setup.as_ref()?;
        setup.instructions().await.ok().flatten()
    }

    fn about_workspace(&self) -> Option<String> {
        self.tools.setup.as_ref()?.about_workspace()
    }
}

/// A subagent at work, boxed, as its work is part of its own agent's.
fn boxed<'a, T: Tokens + Clone + 'a>(
    agent: &'a Agent<Kept, T>,
    cancel: &'a CancellationToken,
    reviewer: &'a RunModel<T>,
    models: Models,
) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
    Box::pin(agent.work(cancel, reviewer, models))
}

/// Whether the reviewer, rather than the user, allowed `call`.
fn reviewed(events: &[Event], call: &Call) -> bool {
    events.iter().rev().take_while(|e| !matches!(e, Event::Assistant { .. })).any(|event| {
        matches!(event, Event::Answered { call_id, by: Answerer::Reviewer, .. } if *call_id == call.id)
    })
}

/// What the user said about `call` alone, since the reply that made it:
/// neither an answer to another call nor the reviewer's counts for it, even
/// under the same id.
fn own(events: &[Event], call: &Call) -> Vec<Event> {
    let made = events.iter().rposition(|event| {
        matches!(event, Event::Assistant { calls, .. } if calls.iter().any(|made| made.id == call.id))
    });
    let about = |event: &&Event| match event {
        Event::Answered {
            by: Answerer::Reviewer,
            ..
        } => false,
        Event::Asked { call_id, .. } | Event::Answered { call_id, .. } => *call_id == call.id,
        Event::User { .. } => true,
        _ => false,
    };
    events[made.unwrap_or(0)..]
        .iter()
        .filter(about)
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::Browse;
    use serde_json::json;

    fn user() -> Event {
        Event::user("hi")
    }

    fn assistant(ids: &[&str]) -> Event {
        Event::Assistant {
            text: String::new(),
            calls: ids.iter().map(|id| call(id)).collect(),
            usage: Default::default(),
            compacted: false,
            paused: false,
            native: Default::default(),
        }
    }

    fn call(id: &str) -> Call {
        Call {
            id: id.into(),
            name: "shell".into(),
            arguments: json!({}),
        }
    }

    fn result(id: &str) -> Event {
        Event::ToolResult {
            call_id: id.into(),
            status: ToolStatus::Ok,
            output: String::new(),
            images: Vec::new(),
            subagent: None,
            page: None,
        }
    }

    #[test]
    fn the_next_step_follows_from_the_saved_events() {
        let finished = Event::Finished {
            outcome: Outcome::Done,
        };
        let browsed = Event::Browsed {
            step: Browse::Open { url: "a".into() },
        };
        let stopped = || crate::commands::stopped(Some(1), "npm test".into());
        for (events, step) in [
            (vec![], Step::Finish(Outcome::Done)),
            // Cut off while it looked at the web.
            (vec![user(), browsed], Step::Ask),
            (vec![user()], Step::Ask),
            (vec![user(), assistant(&[])], Step::Finish(Outcome::Done)),
            (
                vec![user(), assistant(&["a", "b"]), result("a")],
                Step::Run(vec![call("b")]),
            ),
            // A message sent while tools run waits for every result.
            (
                vec![user(), assistant(&["a"]), user()],
                Step::Run(vec![call("a")]),
            ),
            (vec![user(), assistant(&["a"]), result("a")], Step::Ask),
            (
                vec![user(), assistant(&[]), finished.clone(), user()],
                Step::Ask,
            ),
            // The user stopped a command: no reason to go on, nor to end.
            (
                vec![user(), assistant(&[]), finished, stopped()],
                Step::Finish(Outcome::Done),
            ),
            (
                vec![user(), assistant(&["a"]), result("a"), stopped()],
                Step::Ask,
            ),
        ] {
            assert_eq!(next(&events), step, "{events:?}");
        }
    }

    #[test]
    fn a_change_counts_only_the_users_answer_to_it() {
        let change = Call {
            name: "change_setup".into(),
            ..call("a")
        };
        let turn = Event::Assistant {
            text: String::new(),
            calls: vec![change.clone()],
            usage: Default::default(),
            compacted: false,
            paused: false,
            native: Default::default(),
        };
        let asked = Event::Asked {
            call_id: "a".into(),
            tool: "change_setup".into(),
            scope: "x".into(),
            reason: String::new(),
            reviewer: None,
            secrets: Vec::new(),
        };
        let answered = |by| Event::Answered {
            call_id: "a".into(),
            answer: event::Answer::Always,
            by,
            reason: None,
        };
        let allowed = |events: &[Event]| {
            event::permission(&own(events, &change), &change.id, &change.name, None)
        };
        let once = [
            user(),
            turn.clone(),
            asked.clone(),
            answered(Answerer::User),
        ];
        assert_eq!(allowed(&once), Permission::Granted);
        // The same id again, in a later reply, is asked again.
        let again = [&once[..], std::slice::from_ref(&turn)].concat();
        assert_eq!(allowed(&again), Permission::Unasked);
        let reviewed = [user(), turn, asked, answered(Answerer::Reviewer)];
        assert_eq!(allowed(&reviewed), Permission::Waiting);
    }

    #[test]
    fn a_turn_ends_only_once_it_goes_round_in_circles() {
        let mut events = vec![user()];
        let mut step = |status, output: &str| {
            let mut done = result("a");
            if let Event::ToolResult {
                status: how,
                output: said,
                ..
            } = &mut done
            {
                (*how, *said) = (status, output.into());
            }
            events.extend([assistant(&["a"]), done]);
            next(&events)
        };
        for at in 0..500 {
            assert_eq!(step(ToolStatus::Ok, &at.to_string()), Step::Ask);
        }
        for _ in 0..3 * MAX_REPEATS {
            assert_eq!(step(ToolStatus::Running, "still running"), Step::Ask);
        }
        for _ in 1..MAX_REPEATS {
            assert_eq!(step(ToolStatus::Error, "no"), Step::Ask);
        }
        assert_eq!(step(ToolStatus::Error, "no"), Step::Finish(Outcome::Limit));
        events.push(user());
        assert_eq!(next(&events), Step::Ask);
    }
}
