//! A private, short-lived connection from the Mac app that started sharing.
//! There's no reconnect: repeating an input after a lost reply is unsafe.

use std::num::NonZeroU32;

use runner_core::computer::{self, Step, Target, Window};
use runner_core::event::{Answer, Call, Event};
use runner_core::picture::{Message, Picture};

use super::*;

const OVER: &str = "This Computer Use request is no longer open.";

/// Older installations never opted into reviewer-led desktop access.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComputerUse {
    pub enabled: bool,
    pub control: bool,
    #[serde(default)]
    pub desktop: bool,
    #[serde(default)]
    pub automatic: bool,
}

impl Default for ComputerUse {
    fn default() -> Self {
        Self {
            enabled: true,
            control: true,
            desktop: false,
            automatic: false,
        }
    }
}

impl ComputerUse {
    pub fn check(self, desktop: bool, control: bool) -> Result<()> {
        ensure!(self.enabled, "Computer Use is off in Settings.");
        ensure!(
            !desktop || self.desktop,
            "Turn on Desktop sharing in Settings → Computer Use first."
        );
        ensure!(
            !control || self.control,
            "Computer Use is set to Guide only."
        );
        Ok(())
    }

    pub fn check_automatic(self, control: bool) -> Result<()> {
        self.check(true, control)?;
        ensure!(self.automatic, "Automatic desktop access is off.");
        Ok(())
    }

    pub(crate) fn check_window(self, window: &Window) -> Result<()> {
        if window.automatic {
            self.check_automatic(window.control())
        } else {
            self.check(window.target.desktop(), window.control())
        }
    }
}

impl crate::Inner {
    // The desktop and background process share the file, not the same Service.
    pub(crate) fn computer_use(&self) -> ComputerUse {
        let off = ComputerUse {
            enabled: false,
            control: false,
            desktop: false,
            automatic: false,
        };
        match std::fs::read(self.home.join("computer-use.json")) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or(off),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => ComputerUse::default(),
            Err(_) => off,
        }
    }
}

/// One message sent from the composer's Share Screen button. Only the
/// message goes into the run's history. The frame stays on this connection.
#[derive(Debug, Serialize, Deserialize)]
pub struct WindowTurn {
    pub run: Option<String>,
    pub folder: Option<PathBuf>,
    pub model: String,
    pub message: Message,
    #[serde(rename = "app")]
    pub target: Target,
    pub control: bool,
    pub frame: Picture,
}

pub struct WindowSession {
    lines: Lines<BufReader<OwnedReadHalf>>,
    write: OwnedWriteHalf,
}

/// Sent on the originating message's socket only after review. Opening an app
/// does not start a share or return pixels.
#[derive(Debug, Serialize, Deserialize)]
pub enum DesktopRequest {
    Open { app: String },
    Share { control: bool },
}

/// The exact proposal still on screen. An answer to an older question must
/// never allow another action, even if a provider recycles a call ID.
async fn pending(tx: &mut sqlx::SqliteConnection, run: &str, seq: i64) -> Result<(Call, String)> {
    let (id, model): (String, String) =
        sqlx::query_as("SELECT asks, model FROM runs WHERE id = ? AND asks IS NOT NULL")
            .bind(run)
            .fetch_optional(&mut *tx)
            .await?
            .context(OVER)?;
    let events: Vec<(i64, String)> = sqlx::query_as(
        "SELECT seq, body FROM events WHERE run_id = ?
         AND json_extract(body, '$.type') IS NOT 'subagent' ORDER BY seq DESC LIMIT 2",
    )
    .bind(run)
    .fetch_all(&mut *tx)
    .await?;
    let [(at, question), (_, reply)] = events.as_slice() else {
        bail!(OVER)
    };
    let Event::Asked {
        call_id,
        tool,
        reason,
        scope,
        ..
    } = serde_json::from_str(question)?
    else {
        bail!(OVER)
    };
    ensure!(
        *at == seq && id == call_id && computer::is_tool(&tool),
        OVER
    );
    let Event::Assistant { calls, .. } = serde_json::from_str(reply)? else {
        bail!(OVER)
    };
    let [call] = calls.as_slice() else {
        bail!(OVER)
    };
    ensure!(call.id == id && call.name == tool, OVER);
    if computer::asks_to_share(&tool) {
        let expected = computer::share_question(call, &model)?;
        ensure!(expected.reason == reason && expected.scope == scope, OVER);
    }
    Ok((call.clone(), model))
}

impl Service {
    pub fn computer_use(&self) -> ComputerUse {
        self.0.computer_use()
    }

    pub fn set_computer_use(&self, limit: ComputerUse) -> Result<()> {
        mcp::write_private(
            &self.0.home.join("computer-use.json"),
            &serde_json::to_string(&limit)?,
        )
    }

    pub async fn check_window_request(&self, run: &str, seq: i64, call: &Call) -> Result<()> {
        self.computer_use()
            .check(call.name == computer::DESKTOP, call.name == computer::TOOL)?;
        let mut tx = self.0.db.pool().begin().await?;
        ensure!(pending(&mut tx, run, seq).await?.0 == *call, OVER);
        Ok(())
    }

    pub async fn answer_window_request(
        &self,
        run: &str,
        seq: i64,
        call: &Call,
        answer: Answer,
    ) -> Result<()> {
        if answer != Answer::No {
            self.computer_use()
                .check(call.name == computer::DESKTOP, call.name == computer::TOOL)?;
        }
        let mut tx = self.0.db.pool().begin_with("BEGIN IMMEDIATE").await?;
        ensure!(
            answer != Answer::Always
                && (answer == Answer::No || !computer::asks_to_share(&call.name))
                && pending(&mut tx, run, seq).await?.0 == *call,
            OVER
        );
        let start = Db::answer_in(&mut tx, run, &call.id, answer).await?;
        tx.commit().await?;
        match start {
            Some(run) => self.launch(&run, CancellationToken::new()),
            None => self.0.wrote(run),
        }
        Ok(())
    }

    /// Before the app subscribes to the run list. No picker in a CLI or pod.
    pub fn offer_windows(&self) {
        if let Some(background) = &self.0.background {
            background.0.picker.store(true, Ordering::Relaxed);
        }
    }

    /// Answer the exact request `seq` and serve only that scope. Dropping
    /// the future (Stop, double Escape, quit) closes the connection.
    pub async fn share_window<F: Future<Output = Result<Picture>>>(
        &self,
        run: &str,
        seq: i64,
        target: Target,
        control: bool,
        step: impl Fn(Value) -> F,
    ) -> Result<()> {
        let request = Request::ShareWindow {
            run: run.into(),
            seq,
            target,
            control,
        };
        let (_, session) = self.connect_window::<()>(request).await?;
        session.serve(step).await
    }

    /// Return as soon as the message was accepted, so the app can display
    /// the run while serving the window.
    pub async fn start_window(&self, turn: WindowTurn) -> Result<(String, WindowSession)> {
        self.connect_window(Request::StartWindow {
            turn: Box::new(turn),
        })
        .await
    }

    /// Offer access for this message, without capturing anything. An existing
    /// Slack or scheduled run still receives a normal message, with no offer.
    pub async fn start_desktop_turn(
        &self,
        run: Option<String>,
        folder: Option<PathBuf>,
        model: String,
        message: Message,
    ) -> Result<(String, Option<WindowSession>)> {
        self.computer_use().check_automatic(false)?;
        if let Some(id) = &run
            && !self.0.can_pick(id).await
        {
            self.send_message(id, message).await?;
            return Ok((id.clone(), None));
        }
        let (id, session) = self
            .connect_window(Request::DesktopTurn {
                run,
                folder,
                model,
                message,
            })
            .await?;
        Ok((id, Some(session)))
    }

    async fn connect_window<T: serde::de::DeserializeOwned>(
        &self,
        request: Request,
    ) -> Result<(T, WindowSession)> {
        let background = self
            .0
            .background
            .as_ref()
            .context("Open the Mac app to share.")?;
        let (read, mut write) = background.0.connect().await?.into_split();
        write_line(&mut write, &request).await?;
        drop(request);
        let mut lines = BufReader::new(read).lines();
        let ready = lines
            .next_line()
            .await?
            .context("Sharing could not start.")?;
        let ready =
            serde_json::from_str::<Result<T, String>>(&ready)?.map_err(anyhow::Error::msg)?;
        Ok((ready, WindowSession { lines, write }))
    }
}

impl WindowSession {
    pub async fn request(&mut self) -> Result<Option<DesktopRequest>> {
        let next = self.lines.next_line().await?;
        Ok(next.as_deref().map(serde_json::from_str).transpose()?)
    }

    pub async fn respond(&mut self, result: Result<Option<NonZeroU32>>) -> Result<()> {
        write_line(&mut self.write, &result.map_err(|error| error.to_string())).await
    }

    pub async fn serve<F: Future<Output = Result<Picture>>>(
        self,
        step: impl Fn(Value) -> F,
    ) -> Result<()> {
        let Self {
            mut lines,
            mut write,
        } = self;
        while let Some(next) = lines.next_line().await? {
            let args = serde_json::from_str(&next)?;
            let result = tokio::select! {
                biased;
                _ = lines.next_line() => return Ok(()),
                result = step(args) => result.map_err(|err| err.to_string()),
            };
            write_line(&mut write, &result).await?;
        }
        Ok(())
    }
}

pub(super) type Picked = (String, Arc<Window>, mpsc::Receiver<Step>);

impl Host {
    pub(super) async fn prepare_turn(
        &self,
        run: Option<String>,
        folder: Option<PathBuf>,
        model: &str,
        message: Message,
    ) -> Result<Run> {
        let inner = &self.service.0;
        ensure!(
            inner.pickers.load(Ordering::Acquire) > 0 && !inner.connection.lost(),
            "Reopen the Mac app to share."
        );
        ensure!(!model.trim().is_empty(), "Choose a model.");
        let message = crate::checked(folder.as_deref(), message)?;
        let effort = self.service.effort_for(model);
        let prepare = async |workspace: String| {
            let new = crate::db::NewRun {
                id: uuid::Uuid::now_v7().to_string(),
                workspace: &workspace,
                worktree: None,
                plain: folder.is_none(),
                model,
                effort: effort.as_deref(),
                prompt: &message,
                background: String::new(),
                project: None,
            };
            inner.db.window_turn(run.as_deref(), new).await
        };
        let run = match (&run, &folder) {
            (Some(_), None) => prepare(String::new()).await?,
            (None, Some(folder)) => {
                prepare(
                    folder
                        .to_str()
                        .context("The folder's name is not valid text.")?
                        .to_owned(),
                )
                .await?
            }
            (None, None) => self.service.prepare_without_folder(prepare).await?,
            _ => bail!("Choose a new run or an existing one."),
        };
        Ok(run)
    }

    pub(super) async fn desktop_turn(
        &self,
        prepared: Result<Run>,
        lines: Lines<BufReader<OwnedReadHalf>>,
        mut write: OwnedWriteHalf,
    ) -> Result<()> {
        let run = match prepared {
            Ok(run) => run,
            Err(error) => return write_line(&mut write, &Err::<(), _>(error.to_string())).await,
        };
        // The message is saved. Start even if the app has already gone away,
        // but never reconnect a different client to this turn.
        let sent = write_line(&mut write, &Ok::<_, String>(&run.id)).await;
        let desktop = (sent.is_ok() && self.service.computer_use().check_automatic(false).is_ok())
            .then_some(WindowSession { lines, write });
        self.service
            .launch_with_desktop(&run, CancellationToken::new(), desktop);
        sent
    }

    pub(super) async fn start_window(&self, turn: WindowTurn) -> Result<Picked> {
        let inner = &self.service.0;
        let WindowTurn {
            run,
            folder,
            model,
            message,
            target,
            control,
            frame,
        } = turn;
        inner.computer_use().check(target.desktop(), control)?;
        let run = self.prepare_turn(run, folder, &model, message).await?;
        let (window, steps) = Window::new(uuid::Uuid::now_v7().to_string(), model, target, control);
        let window = Arc::new(window.with_frame(frame));
        lock(&inner.windows).insert(run.id.clone(), window.clone());
        self.service.launch(&run, CancellationToken::new());
        Ok((run.id, window, steps))
    }

    pub(super) async fn pick(
        &self,
        run: &str,
        seq: i64,
        target: Target,
        control: bool,
    ) -> Result<Picked> {
        let inner = &self.service.0;
        inner.computer_use().check(target.desktop(), control)?;
        ensure!(
            inner.pickers.load(Ordering::Acquire) > 0 && inner.can_pick(run).await,
            "This run can't use Computer Use."
        );
        let mut tx = inner.db.pool().begin_with("BEGIN IMMEDIATE").await?;
        let (call, model) = pending(&mut tx, run, seq).await?;
        ensure!(
            computer::asks_to_share(&call.name)
                && (call.name == computer::DESKTOP) == target.desktop()
                && (!control || call.arguments["control"] == true),
            OVER
        );
        let start = Db::answer_in(&mut tx, run, &call.id, Answer::Once).await?;
        let (window, steps) = Window::new(call.id, model, target, control);
        let window = Arc::new(window);
        {
            let mut all = lock(&inner.windows);
            ensure!(
                all.get(run).is_none_or(|w| w.closed.is_cancelled()),
                "Sharing is already active."
            );
            all.insert(run.into(), window.clone());
        }
        if let Err(error) = tx.commit().await {
            inner.close_window(run);
            return Err(error.into());
        }
        match start {
            Some(run) => self.service.launch(&run, CancellationToken::new()),
            None => inner.wrote(run),
        }
        Ok((run.into(), window, steps))
    }
}

impl Service {
    pub(super) async fn share(
        &self,
        picked: Result<Picked>,
        started: bool,
        lines: Lines<BufReader<OwnedReadHalf>>,
        mut write: OwnedWriteHalf,
    ) -> Result<()> {
        let picked = match picked {
            Ok(picked) => picked,
            Err(error) => return write_line(&mut write, &Err::<(), _>(error.to_string())).await,
        };
        let ready = write_line(&mut write, &Ok::<_, String>(started.then_some(&picked.0))).await;
        if let Err(error) = ready {
            self.cancel_run(&picked.0).await?;
            return Err(error);
        }
        self.serve_window(picked, WindowSession { lines, write })
            .await
    }

    async fn serve_window(
        &self,
        (run, window, mut steps): Picked,
        session: WindowSession,
    ) -> Result<()> {
        let WindowSession {
            mut lines,
            mut write,
        } = session;
        let serve = async {
            loop {
                let mut step = tokio::select! {
                    biased;
                    _ = lines.next_line() => break,
                    step = steps.recv() => step.context("The run ended.")?,
                };
                if step.reply.is_closed() || self.computer_use().check_window(&window).is_err() {
                    break;
                }
                write_line(&mut write, &step.arguments).await?;
                let image = tokio::select! {
                    biased;
                    () = step.reply.closed() => break,
                    line = lines.next_line() => line?.context("Sharing ended.")?,
                };
                let result: Result<Picture, String> = serde_json::from_str(&image)?;
                if step.reply.send(result).is_err() {
                    break;
                }
            }
            anyhow::Ok(())
        };
        tokio::select! {
            biased;
            () = window.closed.cancelled() => {},
            _ = tokio::time::timeout(Duration::from_secs(15 * 60), serve) => {}
        }
        // Disconnect also stops the model while it is thinking or asking.
        if window.closed.is_cancelled() {
            lock(&self.0.windows).retain(|_, w| !Arc::ptr_eq(w, &window));
        } else {
            self.cancel_run(&run).await?;
        }
        Ok(())
    }
}

impl crate::RunStore {
    pub(crate) fn stop_sharing(&self) {
        self.running.desktop_closed.cancel();
        lock(&self.running.desktop).take();
        self.inner.close_window(&self.run);
    }

    pub(crate) async fn request_desktop(&self, call: &Call, model: &str) -> Result<()> {
        let (request, control) = match call.name.as_str() {
            computer::OPEN => (
                DesktopRequest::Open {
                    app: computer::app_name(call)?.into(),
                },
                true,
            ),
            computer::DESKTOP => {
                let control = call.arguments["control"].as_bool().context(OVER)?;
                (DesktopRequest::Share { control }, control)
            }
            _ => bail!(OVER),
        };
        let mut session = lock(&self.running.desktop).take().context(OVER)?;
        let check = || {
            ensure!(
                self.picker
                    && self.inner.pickers.load(Ordering::Acquire) > 0
                    && !self.inner.connection.lost()
                    && !self.running.desktop_closed.is_cancelled(),
                OVER
            );
            self.inner.computer_use().check_automatic(control)
        };
        check()?;
        let ask = async {
            write_line(&mut session.write, &request).await?;
            let line = session.lines.next_line().await?.context(OVER)?;
            serde_json::from_str::<Result<Option<NonZeroU32>, String>>(&line)?
                .map_err(anyhow::Error::msg)
        };
        let answer = tokio::select! {
            biased;
            () = self.running.desktop_closed.cancelled() => bail!(OVER),
            result = tokio::time::timeout(Duration::from_secs(20), ask) => result.context("The Mac app did not respond.")??,
        };
        check()?;
        if call.name == computer::OPEN {
            ensure!(answer.is_none(), OVER);
            *lock(&self.running.desktop) = Some(session);
            return Ok(());
        }
        let target = Target::Desktop {
            displays: answer.context(OVER)?,
        };
        let (mut window, steps) = Window::new(call.id.clone(), model.into(), target, control);
        window.automatic = true;
        let window = Arc::new(window);
        {
            let mut all = lock(&self.inner.windows);
            ensure!(
                all.get(&self.run).is_none_or(|w| w.closed.is_cancelled()),
                OVER
            );
            all.insert(self.run.clone(), window.clone());
        }
        let service = Service(self.inner.clone());
        let picked = (self.run.clone(), window, steps);
        self.inner.tasks.spawn(async move {
            let _ = service.serve_window(picked, session).await;
        });
        Ok(())
    }
}
