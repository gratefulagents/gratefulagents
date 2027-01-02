//! The agent from a command line.

mod pod;

use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Mutex, PoisonError};

use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, Subcommand};
use nix::sys::termios::{LocalFlags, SetArg, Termios, tcgetattr, tcsetattr};
use runner_core::chatgpt::{SignInMethod, SignInPrompt, SignedOut};
use runner_core::event::{Answer, Answerer, Browse, Event, Live, Outcome};
use runner_core::mcp::{Server, Status};
use runner_core::{Provider, claude, model};
use service::{McpServer, Service, Update};

#[derive(Parser)]
#[command(about = "Run gratefulagents from the command line")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Sign in to ChatGPT, Claude Code or GitHub Copilot
    Login {
        /// Choose chatgpt, claude or copilot
        #[arg(default_value = "chatgpt", value_parser = provider)]
        provider: Provider,
        /// Enter a code on any device (always used for Copilot)
        #[arg(long)]
        device_code: bool,
        // Older clients used this flag for what is now the only Claude flow.
        #[arg(long, hide = true, conflicts_with = "device_code")]
        paste_code: bool,
    },
    /// Forget one sign-in and revoke it when supported
    Logout {
        /// Choose chatgpt, claude or copilot
        #[arg(default_value = "chatgpt", value_parser = provider)]
        provider: Provider,
    },
    /// Give the agent a task and watch it work
    Run {
        prompt: String,
        /// The folder to work in
        #[arg(long, default_value = ".")]
        dir: PathBuf,
        /// Override the default model, e.g. claude-sonnet-4-6 for Claude Code
        #[arg(long)]
        model: Option<String>,
    },
    /// Inspect the harness without starting a run
    Debug {
        #[command(subcommand)]
        command: Debug,
    },
    /// Manage MCP servers, which give the agent more tools
    Mcp {
        #[command(subcommand)]
        command: Mcp,
    },
    /// Work on one run in a Kubernetes pod, as the pod's variables say
    Pod,
}

#[derive(Subcommand)]
enum Debug {
    /// Preview a new local prompt offline, without using a sign-in or starting MCP servers
    Prompt {
        /// Workspace whose instructions and skills to measure
        #[arg(long, default_value = ".")]
        dir: PathBuf,
        /// Override the saved model, e.g. claude-sonnet-4-6 for Claude Code
        #[arg(long)]
        model: Option<String>,
        /// Inspect a child instead of the main agent
        #[arg(long)]
        subagent: bool,
        /// Include the redacted request as JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum Mcp {
    /// List your servers, and those of the project in this folder
    List,
    /// Add a server that runs a command, or one at a web address
    Add {
        name: String,
        /// The address of a web server, instead of a command
        #[arg(long)]
        url: Option<String>,
        /// For the command's environment. VALUE may be ${VARIABLE}
        #[arg(long, value_name = "KEY=VALUE")]
        env: Vec<String>,
        /// To send to a web server. The value may be ${VARIABLE}
        #[arg(long = "header", value_name = "NAME: VALUE")]
        headers: Vec<String>,
        /// The command and its arguments, after --
        #[arg(last = true)]
        command: Vec<String>,
    },
    /// Remove one of your servers
    Remove { name: String },
    /// Sign in to a web server
    Login { name: String },
    /// Let a server of the project in this folder start, as it is now
    Trust { name: String },
    /// Type in the value a server's ${NAME} stands for, kept for you alone
    Value {
        name: String,
        /// Forget it instead
        #[arg(long)]
        forget: bool,
    },
}

fn provider(name: &str) -> Result<Provider, String> {
    Provider::ALL
        .into_iter()
        .find(|p| p.key() == name)
        .ok_or_else(|| "Choose chatgpt, claude or copilot".into())
}

fn main() -> Result<ExitCode> {
    let command = Cli::parse().command;
    // Before any thread starts: it splits into two processes.
    if let Command::Pod = command {
        return Ok(pod::main());
    }
    tokio::runtime::Runtime::new()?.block_on(local(command))
}

async fn local(command: Command) -> Result<ExitCode> {
    let home = service::default_home()?;
    if let Command::Debug {
        command:
            Debug::Prompt {
                dir,
                model,
                subagent,
                json,
            },
    } = command
    {
        let workspace = dir
            .canonicalize()
            .with_context(|| format!("could not open {}", dir.display()))?;
        ensure!(workspace.is_dir(), "Choose a folder to inspect.");
        let view = service::inspect_prompt(&home, &workspace, model, subagent).await?;
        if json {
            println!("{}", serde_json::to_string_pretty(&view)?);
        } else {
            println!("{} · {} · {}", view.provider, view.model, view.role);
            println!("{}\n", view.scope);
            for part in &view.sections {
                let note = if part.redacted { " (redacted)" } else { "" };
                println!("{:<26} {:>7} bytes{note}", part.name, part.bytes);
            }
            println!("Estimated input tokens: {}", view.estimated_tokens);
            println!("Tools: {}", view.tools.join(", "));
            println!("Use --json to inspect the redacted request.");
        }
        return Ok(ExitCode::SUCCESS);
    }
    let service = Service::open(&home, model::http()?).await?;
    match command {
        Command::Login {
            provider: Provider::Claude,
            device_code,
            ..
        } => {
            ensure!(
                !device_code,
                "Claude Code uses a pasted sign-in code instead of --device-code"
            );
            ensure!(
                std::io::stdin().is_terminal(),
                "Open a terminal to paste the sign-in code from Claude."
            );
            let pending = claude::SignIn::start()?;
            println!(
                "Open this page and approve access to Claude Code.\n{}",
                pending.url()
            );
            eprint!("Paste the full code#state or callback URL from Claude (hidden): ");
            let code = read_hidden()?;
            service
                .login(Provider::Claude)
                .complete_claude(pending, &code)
                .await?;
            println!("Signed in to Claude Code.");
        }
        Command::Login {
            provider,
            device_code,
            paste_code,
        } => {
            ensure!(!paste_code, "--paste-code is only for Claude Code");
            let method = if device_code || provider == Provider::Copilot {
                SignInMethod::DeviceCode
            } else {
                SignInMethod::Browser
            };
            service.login(provider).sign_in(method, show).await?;
            println!("Signed in to {}.", provider.name());
        }
        Command::Logout { provider } => match service.login(provider).sign_out().await? {
            SignedOut::NotSignedIn => println!("Not signed in to {}.", provider.name()),
            SignedOut::Forgotten { revoked: Ok(()) } => {
                println!("Signed out of {}.", provider.name())
            }
            SignedOut::Forgotten {
                revoked: Err(reason),
            } => println!(
                "Deleted the sign-in here, but {} did not revoke it: {reason}",
                provider.name()
            ),
        },
        Command::Run { prompt, dir, model } => {
            let dir = dir
                .canonicalize()
                .with_context(|| format!("could not open {}", dir.display()))?;
            let model = run_model(&service, model)?;
            let done = run(&service, &dir, &model, &prompt).await?;
            // With what the agent left running.
            service.shutdown().await;
            return Ok(if done {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            });
        }
        Command::Mcp { command } => mcp(&service, command).await?,
        Command::Pod | Command::Debug { .. } => unreachable!("handled before"),
    }
    Ok(ExitCode::SUCCESS)
}

/// Only an implicit default may use the other subscription, never `--model`.
fn run_model(service: &Service, requested: Option<String>) -> Result<String> {
    let model = match requested {
        Some(model) => model,
        None => service
            .available_model(service.defaults()?.model())
            .to_owned(),
    };
    ensure!(model::valid_id(&model), "Choose a model.");
    let provider = Provider::for_model(&model);
    ensure!(
        service.signed_in(provider),
        "Sign in to {} with `runner login {}` first.",
        provider.name(),
        provider.key()
    );
    Ok(model)
}

async fn mcp(service: &Service, command: Mcp) -> Result<()> {
    let here = std::env::current_dir()?.canonicalize()?;
    match command {
        Mcp::List => {
            let servers = service.mcp_servers(Some(&here))?;
            if servers.is_empty() {
                println!("No MCP servers. Add one with `runner mcp add`.");
            }
            for McpServer {
                name,
                server,
                project,
                trusted,
                shadowed,
                signed_in,
            } in servers
            {
                let notes = [
                    (!project, "yours"),
                    (project, "this project's"),
                    (server.disabled, "off"),
                    (project && !trusted, "not trusted: `runner mcp trust`"),
                    (shadowed, "yours of this name starts instead"),
                    (signed_in, "signed in"),
                ];
                let notes: Vec<&str> = notes
                    .iter()
                    .filter(|(on, _)| *on)
                    .map(|(_, note)| *note)
                    .collect();
                let name = runner_core::tools::visible(&name);
                println!("{name}  {}  ({})", server.describe(), notes.join(", "));
            }
            let values = service.value_names()?;
            if !values.is_empty() {
                println!(
                    "\nValues you typed in for ${{NAME}}s: {}",
                    values.join(", ")
                );
            }
        }
        Mcp::Add {
            name,
            url,
            env,
            headers,
            command,
        } => {
            let mut server = match (url, command.split_first()) {
                (Some(url), None) => Server::url(url),
                (None, Some((program, args))) => Server::command(program, args.to_vec()),
                _ => bail!("give either --url or a command after --"),
            };
            for setting in env {
                let (key, value) = setting.split_once('=').context("--env takes KEY=VALUE")?;
                server.env.insert(key.into(), value.into());
            }
            for header in headers {
                let (key, value) = header
                    .split_once(':')
                    .context("--header takes 'NAME: VALUE'")?;
                server
                    .headers
                    .insert(key.trim().into(), value.trim().into());
            }
            service.add_mcp_server(&name, server.clone())?;
            if server.command.is_some() {
                println!(
                    "Added {name}. Its command runs outside the gratefulagents sandbox, with your permissions, \
                     while a run works. Each call to one of its tools asks you first."
                );
            } else {
                println!(
                    "Added {name}. If it needs you to sign in, run `runner mcp login {name}`."
                );
            }
        }
        Mcp::Remove { name } => {
            service.remove_mcp_server(&name)?;
            println!("Removed {name}.");
        }
        Mcp::Login { name } => {
            let found = find(service, &here, &name)?;
            let open = |url: String| {
                println!("Sign in on this page:\n{url}");
                if url.starts_with("https://") || url.starts_with("http://") {
                    let _ = std::process::Command::new("open").arg(&url).status();
                }
            };
            service.sign_in_mcp_server(&found.server, open).await?;
            println!("Signed in to {name}.");
        }
        Mcp::Trust { name } => {
            let found = find(service, &here, &name)?;
            ensure!(
                found.project,
                "{name} is one of yours, which needs no trust"
            );
            println!(
                "{name} is set up as:\n{}\n\nIt runs outside the gratefulagents sandbox, with your permissions.",
                found.server.settings()
            );
            ensure!(
                std::io::stdin().is_terminal(),
                "not trusted: there is no terminal to ask at"
            );
            eprint!("Trust it? y = yes, anything else = no: ");
            let mut line = String::new();
            std::io::stdin().read_line(&mut line)?;
            ensure!(matches!(line.trim(), "y" | "Y" | "yes"), "not trusted");
            service.trust_mcp_server(&here, &name, Some(&found.server))?;
            println!("Trusted. If the project changes it, it has to be trusted again.");
        }
        Mcp::Value { name, forget: true } => {
            service.save_values(&[(name.clone(), None)])?;
            println!("Forgot the value of {name}.");
        }
        Mcp::Value {
            name,
            forget: false,
        } => {
            ensure!(
                std::io::stdin().is_terminal(),
                "there is no terminal to type it at"
            );
            eprint!("The value of {name}, which only your own servers get (hidden): ");
            let value = read_hidden()?;
            ensure!(!value.is_empty(), "nothing was typed, so nothing changed");
            service.save_values(&[(name.clone(), Some(value))])?;
            println!("Kept. Your servers' settings can use it as ${{{name}}}.");
        }
    }
    Ok(())
}

/// The terminal's settings from before it hid what is typed, while it does.
static SHOWN: Mutex<Option<Termios>> = Mutex::new(None);

/// A line typed at the terminal, without showing it.
fn read_hidden() -> Result<String> {
    let stdin = std::io::stdin();
    let shown = tcgetattr(&stdin)?;
    let mut hidden = shown.clone();
    hidden.local_flags.remove(LocalFlags::ECHO);
    *SHOWN.lock().unwrap_or_else(PoisonError::into_inner) = Some(shown);
    tcsetattr(&stdin, SetArg::TCSANOW, &hidden)?;
    let mut line = String::new();
    let read = stdin.read_line(&mut line);
    show_typing();
    eprintln!();
    read?;
    Ok(line.trim().to_owned())
}

/// Show what is typed again, if it is hidden: reading it cannot be called
/// off, so whoever stops waiting for it does this.
fn show_typing() {
    let mut shown = SHOWN.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(shown) = shown.take() {
        let _ = tcsetattr(std::io::stdin(), SetArg::TCSANOW, &shown);
    }
}

fn find(service: &Service, here: &Path, name: &str) -> Result<McpServer> {
    let servers = service.mcp_servers(Some(here))?;
    let found = servers.into_iter().find(|server| server.name == name);
    found.with_context(|| format!("there is no server named {name}"))
}

/// Follow a new run to the end of its first turn, and say whether it got done.
async fn run(service: &Service, dir: &std::path::Path, model: &str, prompt: &str) -> Result<bool> {
    let run = service.create_run(dir, model, prompt).await?;
    let mut updates = service.watch_run(&run.id, 0);
    let mut out = std::io::stdout();
    // What was already printed of the reply being written.
    let mut printed = String::new();
    let mut servers_told = false;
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
                printed.push_str(&text);
            }
            // Only the reply is written out here.
            Update::Live(Live::Thinking(_)) => {}
            Update::Live(Live::Restart) => {
                writeln!(out, "\n[trying again]")?;
                printed.clear();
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
                    if !std::mem::replace(&mut servers_told, true) {
                        for (name, status) in service.run_mcp_status(&run.id) {
                            match status {
                                Status::Ready(_) => {}
                                Status::Starting => {
                                    eprintln!("[MCP server {name}: still starting]")
                                }
                                Status::SignIn => eprintln!(
                                    "[MCP server {name}: sign in first with `runner mcp login {name}`]"
                                ),
                                Status::Failed(why) => eprintln!("[MCP server {name}: {why}]"),
                            }
                        }
                    }
                    // Also what was added to it, such as its sources.
                    let rest = text.strip_prefix(&printed).unwrap_or_default();
                    if !printed.is_empty() || !rest.is_empty() {
                        writeln!(out, "{rest}")?;
                    }
                    printed.clear();
                    if compacted {
                        writeln!(out, "[condensed the earlier steps to make room]")?;
                    }
                    for call in calls {
                        writeln!(out, "\n> {} {}", call.name, call.arguments)?;
                    }
                }
                Event::ToolResult { output, .. } => writeln!(out, "{output}\n")?,
                Event::PlanLimit { resets_at } => {
                    printed.clear();
                    writeln!(out, "\n[{}]", runner_core::words::plan_limit(resets_at))?;
                }
                Event::Browsed { step } => {
                    let what = match step {
                        Browse::Search { queries } => {
                            format!("searched for {}", queries.join(", "))
                        }
                        Browse::Open { url } => format!("opened {url}"),
                        Browse::Find { url, text } => format!("looked for {text} in {url}"),
                    };
                    writeln!(out, "\n[web: {}]", runner_core::tools::visible(&what))?;
                }
                Event::Asked {
                    call_id,
                    tool,
                    scope,
                    reason,
                    reviewer,
                    secrets,
                } => {
                    let reason = runner_core::words::question(reason, reviewer.as_deref());
                    writeln!(out, "\n{reason}\n\n{scope}\n")?;
                    let change = tool == runner_core::setup::CHANGE
                        || runner_core::project::is_action(&tool);
                    tokio::select! {
                        answer = ask(change, secrets) => {
                            let (answer, values) = answer;
                            service.answer_with(&run.id, &call_id, answer, values).await?;
                        }
                        _ = tokio::signal::ctrl_c() => {
                            show_typing();
                            service.cancel_run(&run.id).await?;
                        }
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
                // The command line follows a turn, which nothing undoes meanwhile.
                Event::Answered { .. }
                | Event::Undone { .. }
                | Event::Redone
                | Event::Moved { .. } => {}
                Event::Subagent { .. } => {}
                Event::CommandOutput {
                    command, output, ..
                } => {
                    writeln!(
                        out,
                        "[output from {command}]\n{}",
                        runner_core::tools::visible(&output)
                    )?;
                }
                Event::CommandEnded { command, how, .. } => {
                    writeln!(out, "[ended: {command}: {how}]")?;
                }
                Event::Reported { text, .. } => {
                    let first = text.lines().next().unwrap_or_default();
                    let what = first
                        .trim_start_matches(runner_core::subagents::FROM_APP)
                        .trim_start_matches("[From Grateful, not the user]") // Saved reports.
                        .trim();
                    writeln!(out, "[{what}]")?;
                }
                Event::Finished { outcome } => {
                    match &outcome {
                        Outcome::Done => {}
                        Outcome::Stopped => eprintln!("[stopped]"),
                        Outcome::Limit => eprintln!("[stopped: it kept repeating the same step]"),
                        Outcome::Failed { error } => eprintln!("[failed: {error}]"),
                    }
                    return Ok(outcome == Outcome::Done);
                }
            },
        }
    }
}

/// What the user says to a question just printed, with the values it asks
/// them to type in. A change to the setup is allowed once at most. With
/// nobody at a terminal to say anything, it is no.
async fn ask(change: bool, secrets: Vec<String>) -> (Answer, Vec<(String, String)>) {
    if !std::io::stdin().is_terminal() {
        eprintln!("[not allowed: there is no terminal to ask at]");
        return (Answer::No, Vec::new());
    }
    if change {
        eprint!("Allow this? y = yes, anything else = no: ");
    } else {
        eprint!("Allow this? y = once, a = always in this run, anything else = no: ");
    }
    let (sender, answer) = tokio::sync::oneshot::channel();
    // Its own thread, because reading a line cannot be called off.
    std::thread::spawn(move || {
        let mut line = String::new();
        let _ = std::io::stdin().read_line(&mut line);
        let answer = match line.trim() {
            "y" | "Y" | "yes" => Answer::Once,
            "a" | "A" | "always" if !change => Answer::Always,
            _ => Answer::No,
        };
        let mut values = Vec::new();
        if answer != Answer::No {
            for name in secrets {
                eprint!("{name}, kept for you alone and never shown to the agent (hidden): ");
                values.push((name, read_hidden().unwrap_or_default()));
            }
        }
        let _ = sender.send((answer, values));
    });
    answer.await.unwrap_or((Answer::No, Vec::new()))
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

    #[tokio::test]
    async fn only_the_default_follows_the_available_subscription() -> Result<()> {
        let home = tempfile::tempdir()?;
        let service = Service::open(home.path(), model::http()?).await?;
        std::fs::write(home.path().join("claude.json"), "{}")?;
        assert_eq!(run_model(&service, None)?, claude::DEFAULT_MODEL);
        let missing = run_model(&service, Some("gpt-test".into())).unwrap_err();
        assert!(missing.to_string().contains("runner login chatgpt"));

        // One that has run out for good is no sign-in.
        let chatgpt = home.path().join("chatgpt.json");
        std::fs::write(&chatgpt, r#"{"access_token":"a","expires_at":1}"#)?;
        assert!(run_model(&service, Some("gpt-test".into())).is_err());
        std::fs::write(&chatgpt, r#"{"access_token":"a","expires_at":4102444800}"#)?;
        for model in ["gpt-test", "claude-test"] {
            assert_eq!(run_model(&service, Some(model.into()))?, model);
        }
        service.login(Provider::Claude).forget().await?;
        let missing = run_model(&service, Some("claude-test".into())).unwrap_err();
        assert!(missing.to_string().contains("runner login claude"));
        assert_eq!(
            run_model(&service, None)?,
            Provider::ChatGpt.default_model()
        );
        let copilot = "copilot/claude-test";
        let missing = run_model(&service, Some(copilot.into())).unwrap_err();
        assert!(missing.to_string().contains("runner login copilot"));
        service.login(Provider::ChatGpt).forget().await?;
        std::fs::write(
            home.path().join("copilot.json"),
            r#"{"access_token":"session","expires_at":4102444800}"#,
        )?;
        assert_eq!(
            run_model(&service, None)?,
            Provider::Copilot.default_model()
        );
        assert_eq!(run_model(&service, Some(copilot.into()))?, copilot);
        assert!(run_model(&service, Some("copilot/".into())).is_err());
        assert!(run_model(&service, Some("claude-test".into())).is_err());
        service.shutdown().await;
        Ok(())
    }

    #[test]
    fn login_and_logout_select_one_subscription() {
        for (args, expected) in [
            (vec![], Provider::ChatGpt),
            (vec!["chatgpt"], Provider::ChatGpt),
            (vec!["claude"], Provider::Claude),
            (vec!["copilot"], Provider::Copilot),
        ] {
            let login =
                Cli::try_parse_from(["runner", "login"].into_iter().chain(args.clone())).unwrap();
            assert!(
                matches!(login.command, Command::Login { provider, device_code: false, paste_code: false } if provider == expected)
            );
            let logout = Cli::try_parse_from(["runner", "logout"].into_iter().chain(args)).unwrap();
            assert!(matches!(logout.command, Command::Logout { provider } if provider == expected));
        }
        let device = Cli::try_parse_from(["runner", "login", "--device-code"]).unwrap();
        assert!(matches!(
            device.command,
            Command::Login {
                provider: Provider::ChatGpt,
                device_code: true,
                paste_code: false,
            }
        ));
        let paste = Cli::try_parse_from(["runner", "login", "claude", "--paste-code"]).unwrap();
        assert!(matches!(
            paste.command,
            Command::Login {
                provider: Provider::Claude,
                paste_code: true,
                ..
            }
        ));
        assert!(
            Cli::try_parse_from(["runner", "login", "claude", "--paste-code", "--device-code"])
                .is_err()
        );
        assert!(Cli::try_parse_from(["runner", "login", "unknown"]).is_err());
    }
}
