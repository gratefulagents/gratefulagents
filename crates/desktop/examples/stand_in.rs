//! A stand-in for a gratefulagents server, to try the app against: the in-memory
//! server on a local port, with a scripted runner for each run in place of
//! pods and a model. Nothing leaves this machine.
//!
//! `cargo run -p desktop --example stand_in -- <folder>` writes the server's
//! address to `<folder>/url` and its install token to `<folder>/token`, then
//! takes commands on stdin:
//!
//! - `away <seconds>`: answer nothing, as while the server restarts
//! - `interrupt`: the latest run's pod goes away
//! - `other [claude|copilot]`: sign the server in to another account (ChatGPT by default)
//! - `forget [claude|copilot]`: the server loses that sign-in (ChatGPT by default)
//! - `lose`: lose the reply to the next message sent
//! - `lose-away <seconds>`: that, and then answer nothing for a while

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use api::testing::TestServer;
use api::{PushLogin, Run, Runner, RunnerClient, Told};
use runner_core::event::{Answer, Call, Event, Live, Outcome, ToolStatus, said};
use runner_core::{Provider, Store};
use serde_json::json;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let folder = PathBuf::from(std::env::args().nth(1).expect("a folder to write to"));
    let server = TestServer::start().await;
    std::fs::write(folder.join("url"), server.url())?;
    write_private(&folder.join("token"), server.install_token())?;
    println!("serving on {}", server.url());

    let latest: Arc<Mutex<Option<Runner>>> = Arc::default();
    tokio::spawn({
        let (server, latest) = (server.clone(), latest.clone());
        async move {
            loop {
                let (runner, run) = server.launches().next_within(Duration::MAX).await.unwrap();
                println!("starting {} for {}", runner.attempt, run.title);
                *latest.lock().unwrap() = Some(runner.clone());
                tokio::spawn(play(server.runner_client(&runner), run));
            }
        }
    });

    let (sender, mut commands) = tokio::sync::mpsc::unbounded_channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lines() {
            let Ok(line) = line else { return };
            if sender.send(line).is_err() {
                return;
            }
        }
    });
    while let Some(command) = commands.recv().await {
        let words: Vec<&str> = command.split_whitespace().collect();
        match words[..] {
            ["away", seconds] => {
                let seconds = seconds.parse().unwrap_or(10);
                server.faults().away(Duration::from_secs(seconds));
            }
            ["interrupt"] => {
                let runner = latest.lock().unwrap().clone();
                if let Some(runner) = runner {
                    let why = "Its pod was evicted: the node ran out of memory.";
                    server.ended(&runner, why).await;
                }
            }
            ["other" | "forget", ..] if words.len() <= 2 => {
                let key = words.get(1).copied().unwrap_or("chatgpt");
                if let Some(provider) = Provider::ALL.into_iter().find(|p| p.key() == key) {
                    if words[0] == "forget" {
                        server.client().delete_login(provider).await?;
                    } else {
                        let other = PushLogin {
                            access_token: format!("another-{key}-account"),
                            refresh_token: format!("another-{key}-refresh"),
                            id_token: None,
                            expires_at: 4_102_444_800,
                            account_id: Some("acct_other".into()),
                        };
                        server.client().push_login(provider, &other).await?;
                    }
                } else {
                    println!("not a provider: {key}");
                }
            }
            ["lose"] => server.faults().lose_next_reply("/messages"),
            ["lose-away", seconds] => {
                let seconds = seconds.parse().unwrap_or(10);
                let faults = server.faults().clone();
                let before = faults.injected();
                faults.lose_next_reply("/messages");
                tokio::spawn(async move {
                    while faults.injected() == before {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                    faults.away(Duration::from_secs(seconds));
                });
            }
            _ => println!("not a command: {command}"),
        }
        println!("done: {command}");
    }
    Ok(())
}

/// One start of a run: what a pod would do, scripted.
async fn play(store: RunnerClient, run: Run) {
    let stopped = store.stopped();
    let script = script(&store, &run);
    let ended = tokio::select! {
        result = script => result,
        told = stopped => match told {
            Ok(Told::Stop) => Store::finish(&store, Outcome::Stopped).await.map(drop),
            // Replaced, which needs nothing more.
            _ => Ok(()),
        },
    };
    if let Err(error) = ended {
        println!("the runner stopped: {error:#}");
    }
}

async fn script(store: &RunnerClient, run: &Run) -> anyhow::Result<()> {
    let before = Store::load(store).await?;
    let inputs = Store::take_inputs(store).await?;
    if before.is_empty() {
        let text = "I'll find out how the tests run here, then run them.";
        say(store, text, Duration::from_millis(120)).await;
        let call = Call {
            id: "call-1".into(),
            name: "shell".into(),
            arguments: json!({"command": "cargo test"}),
        };
        Store::append(store, &[reply(text, vec![call])], &[]).await?;
        let asked = Event::Asked {
            call_id: "call-1".into(),
            tool: "shell".into(),
            scope: "cargo test".into(),
            reason: "Run the tests? They run code from the repository.".into(),
            reviewer: Some("You asked to confirm before running project code.".into()),
            secrets: Vec::new(),
        };
        Store::wait(store, Some(asked)).await?;
        return Ok(());
    }
    let answer = inputs.iter().find_map(|input| match input {
        Event::Answered { answer, .. } => Some(*answer),
        _ => None,
    });
    let said = inputs.iter().rev().find_map(|input| match input {
        Event::User { text, images, .. } => Some(said(text, images.len())),
        _ => None,
    });
    let (result, text) = match (answer, said) {
        (Some(Answer::No), _) => (
            Some((ToolStatus::Error, "The user did not allow this.")),
            "All right, I won't run them.".to_owned(),
        ),
        (Some(_), _) => (
            Some((ToolStatus::Ok, "test result: ok. 42 passed; 0 failed")),
            format!(
                "All 42 tests pass on `{}`. Nothing needed changing.",
                run.branch
            ),
        ),
        (None, Some(said)) if said.contains("slow") => (
            None,
            "Going through the repository one module at a time. The parser is first: it reads \
             each file whole, then splits it into tokens. The checker comes next, and it walks \
             the tree twice, once for names and once for types. Last is the printer, which \
             only formats. Each of them has its own tests, and all of them pass."
                .to_owned(),
        ),
        (None, said) => (None, format!("Noted: {}.", said.unwrap_or_default())),
    };
    if let Some((status, output)) = result {
        let result = Event::ToolResult {
            call_id: "call-1".into(),
            status,
            output: output.into(),
            images: Vec::new(),
            subagent: None,
            page: None,
        };
        Store::append(store, &[result], &[]).await?;
    }
    let pace = if text.len() > 200 { 350 } else { 80 };
    say(store, &text, Duration::from_millis(pace)).await;
    Store::append(store, &[reply(&text, Vec::new())], &[]).await?;
    Store::finish(store, Outcome::Done).await?;
    Ok(())
}

/// Write `text` a word at a time, as a model would.
async fn say(store: &RunnerClient, text: &str, pace: Duration) {
    for (at, word) in text.split(' ').enumerate() {
        let word = if at == 0 {
            word.to_owned()
        } else {
            format!(" {word}")
        };
        Store::live(store, Live::Text(word));
        tokio::time::sleep(pace).await;
    }
}

fn reply(text: &str, calls: Vec<Call>) -> Event {
    Event::Assistant {
        text: text.into(),
        calls,
        usage: Default::default(),
        compacted: false,
        paused: false,
        native: Default::default(),
    }
}

fn write_private(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(text.as_bytes())
}
