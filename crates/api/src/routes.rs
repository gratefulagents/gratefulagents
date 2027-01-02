//! Every route, for [`crate::router`] and the clients alike. `{run}` stands
//! for a run's id. Replies are JSON, or for a watch, one JSON value per line
//! with a blank line every [`crate::HEARTBEAT`] when there is nothing else.

use runner_core::Provider;

// The app's, with the install token. Keep the original ChatGPT paths for
// older clients. Separate paths make a new provider fail on older servers
// instead of silently replacing or returning a ChatGPT credential.

/// GET: [`crate::LoginStatus`]. PUT [`crate::PushLogin`]: the same. DELETE:
/// revoke the sign-in and forget it.
pub const LOGIN: &str = "/v1/login";
/// GET: an [`crate::AccessToken`], for runs on the desktop. POST with a
/// [`runner_core::RejectedToken`]: another one, if the provider refused the
/// one the server still has.
pub const LOGIN_TOKEN: &str = "/v1/login/token";
/// GET: [`crate::GitHubStatus`]. PUT [`crate::PushGitHub`]: the same, once
/// GitHub says whose token it is. DELETE: forget the token.
pub const GITHUB: &str = "/v1/github";
/// GET: [`crate::slack::Status`]. PUT [`crate::slack::Update`] or DELETE
/// `?version=N`: the status after saving or forgetting the settings.
pub const SLACK: &str = "/v1/slack";
/// POST [`crate::slack::Probe`]: [`crate::slack::Check`], without saving.
pub const SLACK_CHECK: &str = "/v1/slack/check";
/// GET: every [`crate::slack::Connection`] there is, that of [`SLACK`] first.
/// POST [`crate::slack::Move`]: the status of what it is for then.
pub const SLACK_CONNECTIONS: &str = "/v1/slack/connections";
/// As [`SLACK`] and [`SLACK_CHECK`], for a Slack of the project's own.
pub const PROJECT_SLACK: &str = "/v1/projects/{project}/slack";
pub const PROJECT_SLACK_CHECK: &str = "/v1/projects/{project}/slack/check";
/// GET: the user's [`crate::automation::Automation`]s. POST a versioned
/// [`crate::automation::Change`] to save, pause, resume, delete or run one.
pub const AUTOMATIONS: &str = "/v1/automations";
/// GET: [`crate::Allowance`], what is left of the ChatGPT plan the server's
/// sign-in is on, as ChatGPT says now.
pub const LIMITS: &str = "/v1/limits";
/// GET: [`crate::LentGitHub`], for the app on the desktop.
pub const GITHUB_TOKEN: &str = "/v1/github/token";
/// GET: the runs, newest activity first. POST [`crate::NewRun`]: the [`crate::Run`].
pub const RUNS: &str = "/v1/runs";
/// POST [`crate::NewRun`]: create the project conversation. Never fall back
/// to starting a regular run on an older server.
pub const COORDINATORS: &str = "/v1/coordinators";
/// GET: [`runner_core::project::Project`]. PUT [`crate::project::Update`]:
/// the project after saving its notes, if the version still matches.
pub const PROJECT: &str = "/v1/runs/{run}/project";
/// GET: every project's [`runner_core::project::Listing`], without its
/// notes. POST [`runner_core::project::Organize`]: the
/// [`runner_core::project::Project`] as it is then.
pub const PROJECTS: &str = "/v1/projects";
/// The same as [`PROJECT`], for one that need not have a run.
pub const PROJECT_BY_ID: &str = "/v1/projects/{project}";
/// POST [`crate::NewRun`]: like [`COORDINATORS`], if its repository is still
/// in this project.
pub const PROJECT_COORDINATORS: &str = "/v1/projects/{project}/coordinators";
/// POST [`crate::NewRun`]: as for [`RUNS`], in this project and without a
/// repository. An older server must not start one outside of it.
pub const PROJECT_RUNS: &str = "/v1/projects/{project}/runs";
/// GET: the runs now, and again whenever one changes.
pub const WATCH_RUNS: &str = "/v1/runs/watch";
/// GET: the [`crate::Run`]. PATCH [`crate::ChangeRun`]: the same, changed.
/// DELETE: delete the run and all it saved, stop its runner and delete its
/// disk. Does nothing if there is no such run.
pub const RUN: &str = "/v1/runs/{run}";
/// GET `?after=N`: [`crate::Update`]s, from just after event N.
pub const WATCH_RUN: &str = "/v1/runs/{run}/watch";
/// POST [`crate::Message`]: leave it for the agent, setting the run going
/// again if it is idle.
pub const MESSAGES: &str = "/v1/runs/{run}/messages";
/// POST [`crate::Unsend`]: the [`crate::Message`], which the agent does not
/// get any more, or null if it has it already or is about to.
pub const UNSEND: &str = "/v1/runs/{run}/messages/unsend";
/// GET: the image `{image}` of the run's as a
/// [`runner_core::picture::Picture`], or null if there is no such run or
/// image. An app that is to send images asks this first, since a server from
/// before there were any would drop them without a word.
pub const IMAGE: &str = "/v1/runs/{run}/images/{image}";
/// POST [`crate::AnswerTo`]: answer the question the run stopped at. Does
/// nothing if it is no longer waiting for that.
pub const ANSWER: &str = "/v1/runs/{run}/answer";
/// POST: stop the run's turn, or once it rests, the commands it left running.
/// Does nothing if it is not working or asking and left none.
pub const CANCEL: &str = "/v1/runs/{run}/cancel";
/// POST: have the agent read what the user wrote now, cutting short what it
/// does. Does nothing if it has read all of it.
pub const READ_NOW: &str = "/v1/runs/{run}/read-now";
/// POST [`crate::MessageSubagent`]: leave it for one of the run's subagents,
/// setting the run going again if it is idle.
pub const MESSAGE_SUBAGENT: &str = "/v1/runs/{run}/subagents/message";
/// POST [`crate::StopSubagent`]: stop one of the run's subagents, with any
/// commands it left running. Does nothing if it is over.
pub const STOP_SUBAGENT: &str = "/v1/runs/{run}/subagents/stop";
/// GET: [`crate::SetupStatus`]. PUT [`crate::PushSetup`]: the same, once it
/// is kept, with the changes in [`SETUP_CHANGES`] made on it again.
pub const SETUP: &str = "/v1/setup";
/// GET: the [`crate::SetupChange`]s runs in the cloud made, oldest first.
/// DELETE `?through=N`: forget those up to N, which the app has made too.
pub const SETUP_CHANGES: &str = "/v1/setup/changes";
/// PUT [`crate::PushSignIn`]: [`crate::SetupStatus`]. DELETE
/// [`crate::ForgetSignIn`]: the same.
pub const SIGN_INS: &str = "/v1/setup/sign-ins";
/// POST [`crate::work::Work`]: [`crate::work::Worked`], once the run's runner
/// has done it.
pub const WORK: &str = "/v1/runs/{run}/work";
/// GET: the [`crate::EnvironmentStatus`] of each repository that has one.
/// PUT [`crate::PushEnvironment`]: its repository's, as it is kept. DELETE
/// [`crate::ForgetEnvironment`]: forget it.
pub const ENVIRONMENTS: &str = "/v1/environments";

// A runner's, with its pod's token, for its own run only.

pub(crate) const PROJECT_SUPPORT: &str = "project=1";

/// GET: [`crate::Loaded`]. Only a runner that says `?project=1` can load a
/// coordinator: an older one would treat it as an ordinary run.
pub const RUNNER: &str = "/v1/runner/runs/{run}";
/// POST [`crate::Save`]: [`crate::Saved`]. As for [`RUNNER`], a coordinator
/// requires `?project=1`, including when taking the first prompt.
pub const SAVE: &str = "/v1/runner/runs/{run}/save";
/// GET: as [`IMAGE`].
pub const RUNNER_IMAGE: &str = "/v1/runner/runs/{run}/images/{image}";
/// POST [`crate::LiveText`]: show it to watchers.
pub const LIVE: &str = "/v1/runner/runs/{run}/live";
/// POST [`crate::LeftRunning`]: show it to the user, and have the run go on if
/// one ended. Also while the run is not running.
pub const COMMANDS: &str = "/v1/runner/runs/{run}/commands";
/// GET `?changes=N`: [`crate::Stop`], as soon as the user presses Stop or
/// [`crate::Stop::changes`] is more than N, or after [`crate::STOP_POLL`] if
/// neither. One that does not say N is from before they could stop a subagent
/// alone, and is told only of Stop.
pub const STOP: &str = "/v1/runner/runs/{run}/stop";
/// POST: [`crate::NextWork`], as soon as the run has work for this runner, or
/// after [`crate::STOP_POLL`] if it has none. Asking is what keeps the run's
/// next message for this runner.
pub const NEXT: &str = "/v1/runner/runs/{run}/next";
/// As [`LOGIN_TOKEN`], limited to a pod running a ChatGPT model.
pub const RUNNER_TOKEN: &str = "/v1/runner/runs/{run}/token";
/// GET: ChatGPT models available for delegation, without an access token.
pub const RUNNER_MODELS: &str = "/v1/runner/runs/{run}/models";
/// POST [`crate::MakeChange`]: [`crate::SetupStatus`], once the change the
/// user allowed is made. Making it again changes nothing.
pub const RUNNER_SETUP: &str = "/v1/runner/runs/{run}/setup";
/// POST [`crate::project::Call`]: what came of the approved action, as text.
pub const PROJECT_ACTION: &str = "/v1/runner/runs/{run}/project-action";
/// POST [`crate::project::Review`]: saved decision and tool result, or ask the user.
pub const PROJECT_REVIEW: &str = "/v1/runner/runs/{run}/project-review";
/// Older runners expect just the array of saved events, even when it is empty.
pub const REVIEW_REASON: &str = "reason=1";
/// Any method: passed on to the user's web server `{server}`, with what
/// signs the user in to it, and its answer passed back.
pub const RUNNER_MCP: &str = "/v1/runner/runs/{run}/mcp/{server}";
/// GET: [`crate::work::NextAsked`], as soon as the user asks for work on the
/// run's files, or after [`crate::STOP_POLL`] if they did not.
pub const RUNNER_WORK: &str = "/v1/runner/runs/{run}/work";
/// POST [`crate::work::Did`]: pass it on to the user.
pub const RUNNER_DID: &str = "/v1/runner/runs/{run}/did";
/// POST [`runner_core::past::Look`]: [`crate::LookedBack`], from the other
/// runs on its repository.
pub const LOOK_BACK: &str = "/v1/runner/runs/{run}/look-back";

/// POST [`crate::MoveIn`]: the [`crate::Run`] a run of the Mac goes on as.
pub const MOVED_IN: &str = "/v1/runs/moved";
/// POST: the [`crate::MoveOut`] of the run, for the Mac, from its runner.
pub const MOVE_OUT: &str = "/v1/runs/{run}/move";
/// POST [`crate::MovedOut`]: end the run, which the Mac has now.
pub const MOVED_OUT: &str = "/v1/runs/{run}/moved";
/// GET: the [`crate::Packed`] files the run moved here with.
pub const RUNNER_PACK: &str = "/v1/runner/runs/{run}/pack";
/// POST: forget the run, which moved here from the Mac, if it never started:
/// it goes on there.
pub const UNMOVE: &str = "/v1/runs/{run}/unmove";

/// GET and PUT work like [`LOGIN`]. DELETE forgets Claude's sign-in.
pub const CLAUDE_LOGIN: &str = "/v1/claude/login";
/// GET returns the desktop's Claude access token. POST with a
/// [`runner_core::RejectedToken`] refreshes it only if it still matches.
pub const CLAUDE_LOGIN_TOKEN: &str = "/v1/claude/login/token";
/// GET: [`crate::Allowance`] for the Claude Code subscription.
pub const CLAUDE_LIMITS: &str = "/v1/claude/limits";
/// As [`CLAUDE_LOGIN_TOKEN`], limited to a pod running a Claude model.
pub const CLAUDE_RUNNER_TOKEN: &str = "/v1/runner/runs/{run}/claude-token";
/// As [`RUNNER_MODELS`], for Claude Code.
pub const CLAUDE_RUNNER_MODELS: &str = "/v1/runner/runs/{run}/claude-models";

/// GET and PUT work like [`LOGIN`]. DELETE forgets Copilot's sign-in.
pub const COPILOT_LOGIN: &str = "/v1/copilot/login";
/// As [`LOGIN_TOKEN`], for a Copilot session, never the GitHub grant.
pub const COPILOT_LOGIN_TOKEN: &str = "/v1/copilot/login/token";
/// GET: [`crate::Allowance`] for the GitHub Copilot subscription.
pub const COPILOT_LIMITS: &str = "/v1/copilot/limits";
/// As [`COPILOT_LOGIN_TOKEN`], limited to a pod running a Copilot model.
pub const COPILOT_RUNNER_TOKEN: &str = "/v1/runner/runs/{run}/copilot-token";
/// As [`RUNNER_MODELS`], for GitHub Copilot.
pub const COPILOT_RUNNER_MODELS: &str = "/v1/runner/runs/{run}/copilot-models";

pub(crate) struct SignInRoutes {
    pub login: &'static str,
    pub limits: &'static str,
    pub token: &'static str,
    pub runner_token: &'static str,
    pub runner_models: &'static str,
}

pub(crate) fn sign_in(provider: Provider) -> SignInRoutes {
    match provider {
        Provider::ChatGpt => SignInRoutes {
            login: LOGIN,
            limits: LIMITS,
            token: LOGIN_TOKEN,
            runner_token: RUNNER_TOKEN,
            runner_models: RUNNER_MODELS,
        },
        Provider::Claude => SignInRoutes {
            login: CLAUDE_LOGIN,
            limits: CLAUDE_LIMITS,
            token: CLAUDE_LOGIN_TOKEN,
            runner_token: CLAUDE_RUNNER_TOKEN,
            runner_models: CLAUDE_RUNNER_MODELS,
        },
        Provider::Copilot => SignInRoutes {
            login: COPILOT_LOGIN,
            limits: COPILOT_LIMITS,
            token: COPILOT_LOGIN_TOKEN,
            runner_token: COPILOT_RUNNER_TOKEN,
            runner_models: COPILOT_RUNNER_MODELS,
        },
    }
}
