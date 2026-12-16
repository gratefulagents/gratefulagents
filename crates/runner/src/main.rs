//! The agent from a command line.

use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use runner_core::chatgpt::{self, SignInMethod, SignInPrompt, SignedOut};
use runner_core::event::{Answer, Answerer, Event, Live, Outcome};
use runner_core::mode::Mode;
use service::{Service, Update};

#[derive(Parser)]
#[command(about = "Runs the Grateful agent")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Sign in with ChatGPT
    Login {
        /// Enter a code on any device instead of opening a browser here
        #[arg(long)]
        device_code: bool,
    },
    /// Revoke the sign-in and delete it
    Logout,
    /// Give the agent a task and watch it work
    Run {
        prompt: String,
        /// The folder to work in
        #[arg(long, default_value = ".")]
        dir: PathBuf,
        #[arg(long, default_value = chatgpt::DEFAULT_MODEL)]
        model: String,
        /// ask: ask before going beyond the folder; plan: change nothing and
        /// give a plan; auto: a reviewer model answers in place of you
        #[arg(long, default_value = "ask")]
        mode: Mode,
    },
}

#[tokio::main]
async fn main() -> Result<ExitCode> {
    let command = Cli::parse().command;
    let service = Service::open(&service::default_home()?, chatgpt::http()).await?;
    let login = service.login();
    match command {
        Command::Login { device_code } => {
            let method = if device_code {
                SignInMethod::DeviceCode
            } else {
                SignInMethod::Browser
            };
            login.sign_in(method, show).await?;
            println!("Signed in.");
        }
        Command::Logout => match login.sign_out().await? {
            SignedOut::NotSignedIn => println!("Not signed in."),
            SignedOut::Forgotten { revoked: Ok(()) } => println!("Signed out."),
            SignedOut::Forgotten {
                revoked: Err(reason),
            } => println!("Deleted the sign-in here, but ChatGPT did not revoke it: {reason}"),
        },
        Command::Run {
            prompt,
            dir,
            model,
            mode,
        } => {
            if !login.is_signed_in() {
                bail!("not signed in; run `runner login` first");
            }
            let dir = dir
                .canonicalize()
                .with_context(|| format!("could not open {}", dir.display()))?;
            let done = run(&service, &dir, &model, mode, &prompt).await?;
            return Ok(if done {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            });
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// Follow a new run to the end of its first turn, and say whether it got done.
async fn run(
    service: &Service,
    dir: &std::path::Path,
    model: &str,
    mode: Mode,
    prompt: &str,
) -> Result<bool> {
    let run = service.create_run(dir, model, mode, prompt).await?;
    let mut updates = service.watch_run(&run.id, 0);
    let mut out = std::io::stdout();
    // Whether the reply being saved was already printed as it was written.
    let mut printed = false;
    loop {
        let update = tokio::select! {
            update = updates.recv() => update.context("lost track of the run")?,
            _ = tokio::signal::ctrl_c() => {
                service.cancel_run(&run.id).await?;
                continue;
            }
        };
        match update {
            Update::Live(Live::Text(text)) => {
                write!(out, "{text}")?;
                out.flush()?;
                printed = true;
            }
            Update::Live(Live::Restart) => {
                writeln!(out, "\n[trying again]")?;
                printed = false;
            }
            Update::Waiting(_) => {}
            Update::Saved { event, .. } => match event {
                Event::User { .. } => {}
                Event::Assistant {
                    text,
                    calls,
                    compacted,
                    ..
                } => {
                    if printed {
                        writeln!(out)?;
                    } else if !text.is_empty() {
                        writeln!(out, "{text}")?;
                    }
                    printed = false;
                    if compacted {
                        writeln!(out, "[condensed the earlier steps to make room]")?;
                    }
                    for call in calls {
                        writeln!(out, "\n> {} {}", call.name, call.arguments)?;
                    }
                }
                Event::ToolResult { output, .. } => writeln!(out, "{output}\n")?,
                Event::Asked {
                    call_id,
                    scope,
                    reason,
                    ..
                } => {
                    writeln!(out, "\n{reason}\n\n{scope}\n")?;
                    tokio::select! {
                        answer = ask() => service.answer(&run.id, &call_id, answer).await?,
                        _ = tokio::signal::ctrl_c() => service.cancel_run(&run.id).await?,
                    }
                }
                Event::Answered {
                    answer,
                    by: Answerer::Reviewer,
                    reason,
                    ..
                } => {
                    let verdict = if answer == Answer::No {
                        "refused"
                    } else {
                        "allowed"
                    };
                    let reason = reason.unwrap_or_default();
                    writeln!(out, "[the reviewer {verdict} this: {reason}]")?;
                }
                Event::Answered { .. } => {}
                Event::Finished { outcome } => {
                    match &outcome {
                        Outcome::Done => {}
                        Outcome::Stopped => eprintln!("[stopped]"),
                        Outcome::Limit => eprintln!("[stopped: too many model calls in one turn]"),
                        Outcome::Failed { error } => eprintln!("[failed: {error}]"),
                    }
                    return Ok(outcome == Outcome::Done);
                }
            },
        }
    }
}

/// What the user says to a question just printed. With nobody at a terminal to
/// say anything, it is no.
async fn ask() -> Answer {
    if !std::io::stdin().is_terminal() {
        eprintln!("[not allowed: there is no terminal to ask at]");
        return Answer::No;
    }
    eprint!("Allow this? y = once, a = always in this run, anything else = no: ");
    let (sender, line) = tokio::sync::oneshot::channel();
    // Its own thread, because reading a line cannot be called off.
    std::thread::spawn(move || {
        let mut line = String::new();
        let _ = std::io::stdin().read_line(&mut line);
        let _ = sender.send(line);
    });
    match line.await.unwrap_or_default().trim() {
        "y" | "Y" | "yes" => Answer::Once,
        "a" | "A" | "always" => Answer::Always,
        _ => Answer::No,
    }
}

fn show(prompt: SignInPrompt) {
    match prompt {
        SignInPrompt::Page { url, opened: true } => {
            println!("Finish signing in in your browser. If it did not open, visit:\n{url}");
        }
        SignInPrompt::Page { url, opened: false } => {
            println!("Visit this page to sign in:\n{url}");
        }
        SignInPrompt::Code { url, code } => println!("Enter the code {code} at {url}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_takes_a_mode_by_name() {
        let mode = |args: &[&str]| {
            let args = [&["runner", "run", "hi"], args].concat();
            match Cli::try_parse_from(args).map(|cli| cli.command) {
                Ok(Command::Run { mode, .. }) => Some(mode),
                _ => None,
            }
        };
        assert_eq!(mode(&[]), Some(Mode::Ask));
        assert_eq!(mode(&["--mode", "plan"]), Some(Mode::Plan));
        assert_eq!(mode(&["--mode", "auto"]), Some(Mode::Auto));
        assert_eq!(mode(&["--mode", "full"]), None);
    }
}
