//! Local Claude Code transport. Rig still encodes the request and decodes
//! Messages events. Only the installed client talks to Claude for inference.

mod input;
mod output;
mod profile;
#[cfg(test)]
mod tests;

pub use profile::Profile;

use std::io::Write;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use nix::unistd::{AccessFlags, Uid, User, access};
use rig_core::http_client::{
    self as http, Bytes, DynHttpClient, HttpClientExt, LazyBody, MultipartForm, Request, Response,
    Result, StatusCode, StreamingResponse,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

use crate::tools::Group;

pub(crate) fn client(http: DynHttpClient, home: &Path) -> DynHttpClient {
    DynHttpClient::new(Local {
        http,
        home: home.to_owned(),
        program: Program::Installed,
        profile: None,
    })
}

struct Local {
    http: DynHttpClient,
    home: PathBuf,
    program: Program,
    profile: Option<Profile>,
}

impl HttpClientExt for Local {
    fn send(
        &self,
        request: Request<Bytes>,
    ) -> impl Future<Output = Result<Response<LazyBody>>> + Send + 'static {
        self.http.send(request)
    }

    fn send_multipart(
        &self,
        request: Request<MultipartForm>,
    ) -> impl Future<Output = Result<Response<LazyBody>>> + Send + 'static {
        self.http.send_multipart(request)
    }

    async fn send_streaming(&self, request: Request<Bytes>) -> Result<StreamingResponse> {
        if request.uri().host() != Some("api.anthropic.com") {
            return self.http.send_streaming(request).await;
        }
        let program = self
            .program
            .path()
            .map_err(|_| problem("grateful_cli_missing"))?;
        let config = if let Some(profile) = &self.profile {
            let (config, _) = profile
                .check()
                .await
                .map_err(|_| problem("grateful_cli_login"))?;
            Some(config)
        } else {
            None
        };
        run(&self.home, &program, config.as_deref(), request).await
    }
}

#[derive(Clone)]
enum Program {
    Installed,
    #[cfg(test)]
    Test(Option<PathBuf>),
}

impl Program {
    // Resolve at use time: a window or background process can outlive an
    // installation or an update that replaces the symlink.
    fn path(&self) -> anyhow::Result<PathBuf> {
        match self {
            Self::Installed => installed(),
            #[cfg(test)]
            Self::Test(path) => path.clone().ok_or_else(|| anyhow::anyhow!("No test CLI")),
        }
    }
}

fn installed() -> anyhow::Result<PathBuf> {
    // A GUI launcher can give the app a private HOME. The native installer
    // puts its symlink in the login account's home, not Grateful's profile.
    let home = User::from_uid(Uid::current())
        .ok()
        .flatten()
        .map(|user| user.dir)
        .or_else(std::env::home_dir);
    let local = home.map(|dir| dir.join(".local/bin/claude"));
    find_program(local.into_iter().chain([
        PathBuf::from("/opt/homebrew/bin/claude"),
        PathBuf::from("/usr/local/bin/claude"),
        PathBuf::from("/usr/bin/claude"),
    ]))
}

// Never search the project's PATH for a program that will receive a token.
fn find_program(paths: impl IntoIterator<Item = PathBuf>) -> anyhow::Result<PathBuf> {
    let mut unavailable = None;
    for path in paths {
        if !path.is_absolute() {
            continue;
        }
        if path.is_file() && access(&path, AccessFlags::X_OK).is_ok() {
            return Ok(path);
        }
        if path.is_symlink() || !matches!(path.try_exists(), Ok(false)) {
            unavailable.get_or_insert(path);
        }
    }
    if let Some(path) = unavailable {
        anyhow::bail!(
            "Claude Code was found at {} but cannot be run. Check the link and its permissions.",
            path.display()
        );
    }
    anyhow::bail!(
        "Could not find Claude Code in your login account’s ~/.local/bin or Homebrew. Install Claude Code and try again."
    )
}

fn problem(reason: &'static str) -> http::Error {
    http::Error::non_success_with_details(
        StatusCode::BAD_REQUEST,
        Default::default(),
        reason.into(),
    )
}

fn failed() -> http::Error {
    problem("grateful_cli_failed")
}

async fn run(
    home: &Path,
    program: &Path,
    config: Option<&Path>,
    request: Request<Bytes>,
) -> Result<StreamingResponse> {
    let mut turn = Turn::start(home, program, config, request)?;
    turn.send(json!({"type":"control_request", "request_id":"init",
        "request":{"subtype":"initialize", "hooks":null}}))
        .await?;
    // An initial rejection (especially a 401) belongs to the regular retry
    // loop. Do not commit to a successful stream until we have a first event.
    let first = turn.next().await?;
    let stream =
        futures_util::stream::try_unfold((turn, Some(first)), |(mut turn, first)| async move {
            let bytes = match first {
                Some(bytes) => bytes,
                None if turn.output.done => return Ok(None),
                None => turn.next().await?,
            };
            Ok(Some((bytes, (turn, None))))
        });
    let stream: http::BoxedStream = Box::pin(stream);
    Ok(Response::builder()
        .header("content-type", "text/event-stream")
        .body(stream)?)
}

// Run and subagent ids have different formats. The CLI requires a UUID.
fn session(id: &str) -> String {
    let hash = format!("{:x}", Sha256::digest(id));
    format!(
        "{}-{}-4{}-8{}-{}",
        &hash[..8],
        &hash[8..12],
        &hash[13..16],
        &hash[17..20],
        &hash[20..32]
    )
}

// A turn owns the entire process group. Dropping a stream, including on
// cancellation or a reviewer timeout, stops the client and removes its files.
struct Turn {
    _group: Group,
    _child: Child,
    _home: tempfile::TempDir,
    stdin: ChildStdin,
    lines: Lines<BufReader<ChildStdout>>,
    body: Value,
    output: output::Output,
    profile: bool,
}

fn command(program: &Path, cwd: &Path, config: &Path) -> Command {
    let mut command = Command::new(program);
    command
        .current_dir(cwd)
        .env_clear()
        .env("HOME", config)
        .env("CLAUDE_CONFIG_DIR", config)
        .env("TMPDIR", cwd)
        .env("PATH", "/usr/bin:/bin:/opt/homebrew/bin:/usr/local/bin")
        .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
        .env("DISABLE_AUTOUPDATER", "1")
        .env("ENABLE_TOOL_SEARCH", "false")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .kill_on_drop(true);
    command
}

fn sdk(program: &Path, cwd: &Path, config: &Path) -> Command {
    let mut command = command(program, cwd, config);
    command.args([
        "-p",
        "--verbose",
        "--input-format=stream-json",
        "--output-format=stream-json",
        "--include-partial-messages",
        "--no-session-persistence",
        "--setting-sources=",
        "--disable-slash-commands",
        "--strict-mcp-config",
        "--restricted",
        "--no-chrome",
        "--permission-mode=dontAsk",
        "--max-turns=6",
    ]);
    command
}

impl Turn {
    fn start(
        home: &Path,
        program: &Path,
        config: Option<&Path>,
        request: Request<Bytes>,
    ) -> Result<Self> {
        let id = request
            .headers()
            .get("x-claude-code-session-id")
            .and_then(|h| h.to_str().ok())
            .ok_or_else(failed)?;
        let body: Value = serde_json::from_slice(request.body()).map_err(|_| failed())?;
        let model = body["model"]
            .as_str()
            .filter(|s| s.starts_with("claude-"))
            .ok_or_else(failed)?;
        let dir = tempfile::Builder::new()
            .prefix("claude-")
            .tempdir_in(config.unwrap_or(home))
            .map_err(|_| failed())?;
        let cwd = dir.path().canonicalize().map_err(|_| failed())?;
        let system = cwd.join("instructions");
        let instructions = body["system"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|part| part["text"].as_str())
            .filter(|text| *text != super::messages::IDENTITY)
            .collect::<Vec<_>>()
            .join("\n\n");
        crate::mcp::write_private(&system, &instructions).map_err(|_| failed())?;
        let mut command = sdk(program, &cwd, config.unwrap_or(&cwd));
        command
            .arg(format!("--session-id={}", session(id)))
            .arg(format!("--model={model}"))
            .arg("--system-prompt-file")
            .arg(system);
        if let Some(effort) = body["output_config"]["effort"].as_str() {
            command.arg(format!("--effort={effort}"));
        } else if let Some(budget) = body["thinking"]["budget_tokens"].as_u64() {
            command.env("MAX_THINKING_TOKENS", budget.to_string());
        }
        if let Some(at) = body["context_management"]["edits"][0]["trigger"]["value"].as_u64() {
            command.arg(format!("--autocompact={at}"));
        }
        let schema = &body["output_config"]["format"]["schema"];
        let web = body["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|t| t["name"] == "web_search");
        if schema.is_object() {
            command
                .args([
                    "--tools=",
                    "--allowedTools=StructuredOutput",
                    "--json-schema",
                ])
                .arg(schema.to_string());
        } else {
            if web {
                command.args(["--tools=WebSearch", "--allowedTools=WebSearch"]);
            } else {
                command.arg("--tools=");
            }
            if !input::tools(&body).is_empty() {
                command.args([
                    "--mcp-config",
                    r#"{"mcpServers":{"grateful":{"type":"sdk","name":"grateful"}}}"#,
                ]);
            }
        }

        let mut child = if config.is_some() {
            if request.headers().contains_key("authorization")
                || request.headers().contains_key("x-api-key")
            {
                return Err(failed());
            }
            command.spawn().map_err(|_| problem("grateful_cli_start"))?
        } else {
            let token = request
                .headers()
                .get("authorization")
                .and_then(|h| h.to_str().ok())
                .and_then(|h| h.strip_prefix("Bearer "))
                .filter(|s| !s.is_empty() && s.len() <= 4096)
                .ok_or_else(failed)?;
            with_token(command, token)?
        };
        let group = Group::of(&child);
        Ok(Self {
            stdin: child.stdin.take().ok_or_else(failed)?,
            lines: BufReader::new(child.stdout.take().ok_or_else(failed)?).lines(),
            _group: group,
            _child: child,
            _home: dir,
            output: output::Output::new(schema.is_object(), web),
            profile: config.is_some(),
            body,
        })
    }

    async fn send(&mut self, value: Value) -> Result<()> {
        let mut line = value.to_string();
        line.push('\n');
        self.stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|_| failed())
    }

    async fn next(&mut self) -> Result<Bytes> {
        loop {
            let line = tokio::time::timeout(Duration::from_secs(300), self.lines.next_line())
                .await
                .map_err(|_| failed())?
                .map_err(|_| failed())?
                .ok_or_else(failed)?;
            let message: Value = serde_json::from_str(&line).map_err(|_| failed())?;
            match message["type"].as_str() {
                Some("control_request") => self.send(control(&self.body, &message)).await?,
                Some("control_response") if message["response"]["request_id"] == "init" => {
                    if message["response"]["subtype"] != "success" || self.output.sent {
                        return Err(failed());
                    }
                    if self.profile && !profile::subscription(&message["response"]["response"]) {
                        return Err(problem("grateful_cli_login"));
                    }
                    self.output.sent = true;
                    self.send(input::prompt(&self.body)).await?;
                }
                _ => {
                    if let Some(bytes) = self.output.read(&self.body, message)? {
                        return Ok(bytes);
                    }
                }
            }
        }
    }
}

// A sign-in managed by Grateful lends only its short-lived access token.
// No credential goes in argv, the environment, a file or the prompt.
fn with_token(mut command: Command, token: &str) -> Result<Child> {
    let (read, mut write) = std::io::pipe().map_err(|_| failed())?;
    let fd = read.as_raw_fd();
    command.env("CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR", fd.to_string());
    // SAFETY: fcntl is async-signal-safe. Only this child inherits the
    // reader; `read` stays open until spawn returns.
    unsafe {
        command.pre_exec(move || {
            if nix::libc::fcntl(fd, nix::libc::F_SETFD, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = command.spawn().map_err(|_| problem("grateful_cli_start"))?;
    drop(read);
    write.write_all(token.as_bytes()).map_err(|_| failed())?;
    Ok(child)
}

// The SDK server advertises definitions only. Even if the CLI asks us to
// execute a tool, it cannot do so. The agent handles the streamed call once.
fn control(body: &Value, message: &Value) -> Value {
    let request = &message["request"];
    let rpc = &request["message"];
    let id = &message["request_id"];
    let reject = || {
        json!({"type":"control_response","response":{
        "subtype":"error", "request_id":id, "error":"Not allowed"}})
    };
    if request["subtype"] != "mcp_message" || request["server_name"] != "grateful" {
        return reject();
    }
    let result = match rpc["method"].as_str() {
        Some("initialize") => json!({"protocolVersion":rpc["params"]["protocolVersion"],
            "capabilities":{"tools":{}},"serverInfo":{"name":"grateful","version":"1.0.0"}}),
        Some("notifications/initialized" | "ping") => json!({}),
        Some("tools/list") => json!({"tools":input::tools(body)}),
        Some("tools/call") => {
            json!({"isError":true,"content":[{"type":"text","text":"Grateful runs this tool."}]})
        }
        _ => return reject(),
    };
    let mut response = json!({"jsonrpc":"2.0", "result":result});
    if let Some(id) = rpc.get("id") {
        response["id"] = id.clone();
    }
    json!({"type":"control_response","response":{"subtype":"success", "request_id":id,
        "response":{"mcp_response":response}}})
}
