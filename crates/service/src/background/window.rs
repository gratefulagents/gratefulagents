//! A private, short-lived connection from the desktop that picked the window.
//! There's no reconnect: repeating an input after a lost reply is unsafe.

use runner_core::computer::{self, Step, Window};
use runner_core::event::{Answer, Call, Event};
use runner_core::picture::Picture;

use super::*;

const OVER: &str = "This window request is no longer open.";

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
    if tool == computer::SHARE {
        let expected = computer::share_question(call, &model)?;
        ensure!(expected.reason == reason && expected.scope == scope, OVER);
    }
    Ok((call.clone(), model))
}

impl Service {
    pub async fn check_window_request(&self, run: &str, seq: i64, call: &Call) -> Result<()> {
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
        let mut tx = self.0.db.pool().begin_with("BEGIN IMMEDIATE").await?;
        ensure!(
            answer != Answer::Always
                && (answer == Answer::No || call.name != computer::SHARE)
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

    /// Answer the exact request `seq` and serve just this window. Dropping
    /// the future (Stop, double Escape, quit) closes the connection.
    pub async fn share_window<F: Future<Output = Result<Picture>>>(
        &self,
        run: &str,
        seq: i64,
        app: String,
        control: bool,
        step: impl Fn(Value) -> F,
    ) -> Result<()> {
        let background = self
            .0
            .background
            .as_ref()
            .context("Open the Mac app to share a window.")?;
        let (read, mut write) = background.0.connect().await?.into_split();
        let request = Request::ShareWindow {
            run: run.into(),
            seq,
            app,
            control,
        };
        write_line(&mut write, &request).await?;
        let mut lines = BufReader::new(read).lines();
        let ready = lines
            .next_line()
            .await?
            .context("Window sharing could not start.")?;
        serde_json::from_str::<Result<(), String>>(&ready)?.map_err(anyhow::Error::msg)?;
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

impl Host {
    async fn pick(
        &self,
        run: &str,
        seq: i64,
        app: &str,
        control: bool,
    ) -> Result<(Arc<Window>, mpsc::Receiver<Step>)> {
        let inner = &self.service.0;
        ensure!(
            inner.pickers.load(Ordering::Acquire) > 0 && inner.can_pick(run).await,
            "This run can't share a window."
        );
        let mut tx = inner.db.pool().begin_with("BEGIN IMMEDIATE").await?;
        let (call, model) = pending(&mut tx, run, seq).await?;
        ensure!(
            call.name == computer::SHARE && (!control || call.arguments["control"] == true),
            OVER
        );
        let start = Db::answer_in(&mut tx, run, &call.id, Answer::Once).await?;
        let (window, steps) = Window::new(call.id, model, app, control);
        let window = Arc::new(window);
        {
            let mut all = lock(&inner.windows);
            ensure!(
                all.get(run).is_none_or(|w| w.closed.is_cancelled()),
                "A window is already shared."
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
        Ok((window, steps))
    }

    pub(super) async fn share(
        &self,
        run: String,
        seq: i64,
        app: String,
        control: bool,
        mut lines: Lines<BufReader<OwnedReadHalf>>,
        mut write: OwnedWriteHalf,
    ) -> Result<()> {
        let (window, mut steps) = match self.pick(&run, seq, &app, control).await {
            Ok(picked) => picked,
            Err(error) => return write_line(&mut write, &Err::<(), _>(error.to_string())).await,
        };
        let serve = async {
            write_line(&mut write, &Ok::<_, String>(())).await?;
            loop {
                let mut step = tokio::select! {
                    biased;
                    _ = lines.next_line() => break,
                    step = steps.recv() => step.context("The run ended.")?,
                };
                if step.reply.is_closed() {
                    break;
                }
                write_line(&mut write, &step.arguments).await?;
                let image = tokio::select! {
                    biased;
                    () = step.reply.closed() => break,
                    line = lines.next_line() => line?.context("The window closed.")?,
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
            lock(&self.service.0.windows).retain(|_, w| !Arc::ptr_eq(w, &window));
        } else {
            self.service.cancel_run(&run).await?;
        }
        Ok(())
    }
}
