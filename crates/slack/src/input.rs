//! Filter before saving anything. A bot event and a mention can describe
//! the very same message; neither the event ID nor the envelope ID suffices.

use std::future::Future;

use anyhow::Result;
use api::slack::Config;
use runner_core::model::ModelChoice;
use serde_json::{Value, json};

use crate::{Web, field, identifier, question, valid_branch};

pub fn root(event: &Value) -> &str {
    event["thread_ts"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| field(event, "ts"))
}

pub fn task(event: &Value, bot: &str) -> String {
    field(event, "text")
        .replacen(&format!("<@{bot}>"), "", 1)
        .trim()
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// Why `!new` starts no run in the thread it was sent in.
pub const WITH_CONVERSATION: &str =
    "This thread is with the project’s conversation. Send that in a new message to start a run.";
/// Why `!project` reaches nobody there.
pub const WITH_RUN: &str = "This thread has a run of its own. Send that in a new message to talk to the project’s conversation.";
/// Why nothing does, once the Slack is used for something else.
pub const WITH_ANOTHER: &str = "This thread was with the conversation of a project that this Slack is no longer for. Send that in a new message.";

pub fn command(task: &str) -> (&str, &str) {
    let (name, rest) = task.split_once(char::is_whitespace).unwrap_or((task, ""));
    (name, rest.trim_start())
}

/// Whether the owner's DM is for the project's conversation, where all others
/// are too if it is `open`. None if that depends on the thread it is in.
pub fn for_conversation(event: &Value, bot: &str, open: bool) -> Option<bool> {
    let text = task(event, bot);
    match command(&text).0 {
        "!project" => Some(true),
        _ if root(event) != field(event, "ts") => None,
        "!new" | "!code" => Some(false),
        _ => Some(open),
    }
}

/// What a message is known by.
pub fn key(channel: &str, ts: &str) -> String {
    format!("msg:{channel}:{ts}")
}

#[derive(Default, Debug)]
pub struct Options<'a> {
    pub repo: Option<&'a str>,
    pub branch: Option<&'a str>,
    pub model: Option<&'a str>,
    pub effort: Option<&'a str>,
    pub task: String,
}

/// An explicit override for a new run, not a change to the connection.
pub struct Choice {
    pub model: String,
    pub effort: Option<String>,
}

fn plain(name: &str) -> bool {
    (1..=128).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        && !crate::sensitive(name)
}

fn model_id(id: &str) -> bool {
    plain(id.strip_prefix(runner_core::copilot::PREFIX).unwrap_or(id))
}

pub fn valid_model(config: &Config) -> bool {
    (config.model.is_empty() || model_id(&config.model))
        && config
            .effort
            .as_deref()
            .is_none_or(|s| s.is_empty() || plain(s))
}

impl Options<'_> {
    pub fn overrides(&self) -> bool {
        self.model.is_some() || self.effort.is_some()
    }

    pub fn choice(&self, default: &str, listed: &[ModelChoice]) -> Result<Choice, String> {
        let model = if let Some(given) = self.model {
            let known: Vec<_> = listed
                .iter()
                .filter(|m| model_id(&m.id))
                .map(|m| m.id.clone())
                .collect();
            model(given, &known).ok_or_else(|| {
                if known.is_empty() {
                    "I couldn’t list your models. Give the model’s whole name.".into()
                } else {
                    format!("I don’t know that model. Choose from: {}", known.join(", "))
                }
            })?
        } else {
            default.to_owned()
        };
        let mut effort = self
            .effort
            .filter(|e| !e.eq_ignore_ascii_case("default"))
            .map(str::to_owned);
        if let Some(wanted) = &effort
            && let Some(choice) = listed.iter().find(|m| m.id == model)
        {
            let levels = choice
                .levels
                .iter()
                .map(|l| l.effort.as_str())
                .filter(|level| plain(level));
            let Some(level) = levels.clone().find(|e| e.eq_ignore_ascii_case(wanted)) else {
                let levels = levels.chain(["default"]).collect::<Vec<_>>().join(", ");
                return Err(format!(
                    "For {model}, choose one reasoning effort: {levels}."
                ));
            };
            effort = Some(level.to_owned());
        }
        Ok(Choice { model, effort })
    }
}

/// Show only IDs the owner can use in a message, never provider-supplied markup.
pub fn menu(listed: &[ModelChoice]) -> Result<String, &'static str> {
    let mut lines = Vec::new();
    for model in listed.iter().filter(|model| model_id(&model.id)) {
        let levels = model
            .levels
            .iter()
            .map(|l| l.effort.as_str())
            .filter(|level| plain(level))
            .collect::<Vec<_>>();
        lines.push(if levels.is_empty() {
            format!("`{}`", model.id)
        } else {
            format!("`{}`: {}", model.id, levels.join(", "))
        });
    }
    if lines.is_empty() {
        return Err("I couldn’t list your models. Check your sign-in and try again.");
    }
    Ok(format!(
        "Use `model=ID` and optionally `effort=LEVEL` when starting a run.\n{}",
        lines.join("\n")
    ))
}

/// A model by its ID, or by part of that, like `opus`. The best and newest
/// are known first.
pub fn model(given: &str, known: &[String]) -> Option<String> {
    let given = given.to_ascii_lowercase();
    let part = format!("-{given}-");
    let named = known.iter().find(|id| id.eq_ignore_ascii_case(&given));
    let fits = || {
        known
            .iter()
            .find(|id| format!("-{id}-").to_ascii_lowercase().contains(&part))
    };
    // Not every model is known here.
    let whole = given.starts_with("gpt-")
        || given.starts_with("claude-")
        || given.starts_with(runner_core::copilot::PREFIX);
    named
        .or_else(fits)
        .cloned()
        .or_else(|| whole.then_some(given))
}

// Preserve indentation and ignore option-looking words inside code.
pub fn options(text: &str) -> Result<Options<'_>, &'static str> {
    let mut parsed = Options::default();
    let mut code = false;
    for token in text.split_inclusive(char::is_whitespace) {
        let word = token.trim_end();
        if !code && !word.contains('`') {
            if let Some(name) = word.strip_prefix("repo=") {
                if name.is_empty() || parsed.repo.replace(name).is_some() {
                    return Err("Give one repository, like repo=team/api.");
                }
                continue;
            }
            if let Some(branch) = word.strip_prefix("branch=") {
                if !valid_branch(branch) || parsed.branch.replace(branch).is_some() {
                    return Err("Give one valid base branch, like branch=main.");
                }
                continue;
            }
            if let Some(model) = word.strip_prefix("model=") {
                if !model_id(model) || parsed.model.replace(model).is_some() {
                    return Err("Give one model, like model=opus.");
                }
                continue;
            }
            if let Some(effort) = word.strip_prefix("effort=") {
                if !plain(effort) || parsed.effort.replace(effort).is_some() {
                    return Err("Give one reasoning effort, like effort=high.");
                }
                continue;
            }
        }
        if word.matches('`').count() % 2 != 0 {
            code = !code;
        }
        parsed.task.push_str(token);
    }
    parsed.task = parsed.task.trim().into();
    Ok(parsed)
}

pub fn can_use(config: &Config, im: &str, user: &str, channel: &str) -> bool {
    if channel == im {
        return user == config.owner;
    }
    config.channels.iter().any(|c| c == channel)
        && (user == config.owner || config.commanders.iter().any(|c| c == user))
}

pub struct Admission<'a> {
    pub web: &'a Web,
    pub config: &'a Config,
    pub im: &'a str,
    pub app_id: &'a str,
    pub bot_id: &'a str,
}

pub struct Delivery {
    pub key: String,
    pub lane: String,
    pub body: Value,
}

impl Admission<'_> {
    // Slack can show just one installation even when several saw the event.
    // The bot's visibility never proves the owner was in a conversation.
    fn visible(&self, payload: &Value, bot: bool) -> bool {
        let member = if bot { self.bot_id } else { &self.config.owner };
        payload["authorizations"].as_array().is_some_and(|items| {
            items.iter().any(|a| {
                a["is_bot"] == bot
                    && a["user_id"] == member
                    && (a["team_id"] == self.config.team || (bot && a["team_id"].is_null()))
            })
        })
    }

    async fn authorized(&self, payload: &Value, bot: bool) -> Result<bool> {
        if self.visible(payload, bot) {
            return Ok(true);
        }
        let context = field(payload, "event_context");
        if context.is_empty() {
            return Ok(false);
        }
        let list = self
            .web
            .call(
                "apps.event.authorizations.list",
                json!({"event_context":context,"limit":100}),
            )
            .await?;
        Ok(self.visible(&list, bot))
    }

    /// Admit an `events_api` payload. `route(channel, thread, lane)` returns
    /// the known thread, an empty string for a Code channel, or `None`.
    pub async fn event<F, Fut>(&self, payload: &Value, route: F) -> Result<Option<Delivery>>
    where
        F: FnOnce(String, String, String) -> Fut,
        Fut: Future<Output = Result<Option<String>>>,
    {
        let config = self.config;
        if payload["api_app_id"]
            .as_str()
            .is_some_and(|id| id != self.app_id)
            || payload["team_id"] != config.team
            || payload["is_ext_shared_channel"] == true
        {
            return Ok(None);
        }
        let event = &payload["event"];
        let user = field(event, "user");
        let channel = field(event, "channel");
        let kind = field(event, "type");
        let owner = user == config.owner;
        let home = kind == "app_home_opened" && event["tab"] == "home" && owner;
        if (!home && !matches!(kind, "app_mention" | "message" | "agent_session_stopped"))
            || user.is_empty()
            || user == self.bot_id
            || event["bot_id"].is_string()
            || event["bot_profile"].is_object()
            || event["app_id"].is_string()
            || event["hidden"] == true
            || event["is_bot"] == true
            || event["user_profile"]["is_bot"] == true
            || ["team", "user_team", "source_team"]
                .iter()
                .any(|&key| event[key].as_str().is_some_and(|t| t != config.team))
        {
            return Ok(None);
        }
        let stop = kind == "agent_session_stopped";
        let ts = field(event, if stop { "event_ts" } else { "ts" });
        let direct = channel == self.im;
        if config.draft_runs
            && !owner
            && !direct
            && !stop
            && question::addressed(event, &config.owner)
        {
            // A co-mention can also arrive as app_mention. Wait for the
            // owner's message event, never a second proposal or command.
            if kind != "message" || payload["api_app_id"] != self.app_id {
                return Ok(None);
            }
            let Some(job) = question::delivery(event) else {
                return Ok(None);
            };
            return Ok(self.authorized(payload, false).await?.then_some(job));
        }
        if !matches!(
            field(event, "subtype"),
            "" | "file_share" | "thread_broadcast"
        ) {
            return Ok(None);
        }
        let allowed = can_use(config, self.im, user, channel);
        if !home
            && (channel.is_empty()
                || ts.is_empty()
                || !(allowed || (config.code && owner && identifier(channel, "CG"))))
        {
            return Ok(None);
        }
        let mentioned =
            kind == "app_mention" || field(event, "text").contains(&format!("<@{}>", self.bot_id));
        let thread = root(event);
        let mut lane = format!("{channel}:{thread}");
        if !home && !direct && (!mentioned || !allowed || config.code) {
            match route(channel.to_owned(), thread.to_owned(), lane.clone())
                .await?
                .as_deref()
            {
                Some("") if config.code && owner => lane = format!("{channel}:"),
                Some("") => return Ok(None),
                Some(_) if allowed => (),
                None if mentioned && allowed => (),
                _ => return Ok(None),
            }
        }
        // These can arrive with only the user's installation and no event_context.
        // The DM must be the one we opened with the verified bot, never another IM.
        let own_home = home && payload["api_app_id"] == self.app_id && direct;
        let own_dm = config.draft_runs
            && direct
            && owner
            && kind == "message"
            && payload["api_app_id"] == self.app_id
            && self.visible(payload, false);
        if !own_home && !own_dm && !self.authorized(payload, true).await? {
            return Ok(None);
        }
        if home {
            return Ok(Some(Delivery {
                key: format!("home:{}", field(payload, "event_id")),
                lane: "home".into(),
                body: json!({"type":"home"}),
            }));
        }
        let key = if stop {
            format!("stop:{channel}:{ts}")
        } else {
            key(channel, ts)
        };
        Ok(Some(Delivery {
            key,
            lane,
            body: body(event),
        }))
    }
}

// Don't retain action tokens, unfurls, nested messages, or profiles
// while the request waits for its turn.
fn body(event: &Value) -> Value {
    let mut body = json!({});
    for key in [
        "type",
        "user",
        "channel",
        "text",
        "thread_ts",
        "ts",
        "subtype",
        "app_context",
        "files",
    ] {
        if let Some(value) = event.get(key) {
            body[key] = value.clone();
        }
    }
    if event["attachments"]
        .as_array()
        .is_some_and(|a| !a.is_empty())
        || !event["file"].is_null()
    {
        body["attachments"] = json!([true]);
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commanders_can_only_use_configured_channels() {
        let mut config = Config {
            owner: "U1".into(),
            commanders: vec!["U2".into()],
            channels: vec!["C1".into()],
            ..Config::default()
        };
        assert!(can_use(&config, "D1", "U1", "D1"));
        assert!(!can_use(&config, "D1", "U2", "D1"));
        assert!(can_use(&config, "D1", "U2", "C1"));
        assert!(!can_use(&config, "D1", "U2", "C2"));
        config.commanders.clear();
        assert!(!can_use(&config, "D1", "U2", "C1"));
        assert!(can_use(&config, "D1", "U1", "C1"));
    }

    #[test]
    fn what_is_for_the_conversation_is_known_before_it_is_read() {
        let dm = |text: &str, thread: Option<&str>| {
            let mut event = json!({"type":"message", "ts":"10.2", "text":text});
            event["thread_ts"] = json!(thread);
            event
        };
        for (text, thread, open, expected) in [
            ("How is it going?", None, true, Some(true)),
            ("How is it going?", None, false, Some(false)),
            ("How is it going?", Some("10.2"), true, Some(true)),
            ("!read #general What is new?", None, true, Some(true)),
            ("!new Fix the login", None, true, Some(false)),
            ("!project How is it going?", None, false, Some(true)),
            ("!project And now?", Some("10.1"), false, Some(true)),
            ("And now?", Some("10.1"), true, None),
        ] {
            let found = for_conversation(&dm(text, thread), "UB", open);
            assert_eq!(found, expected, "{text}");
        }
    }

    #[test]
    fn retain_files_but_only_mark_attachments() {
        let event = json!({
            "type": "message", "files": [{"id": "F1"}],
            "attachments": [{"text": "unfurl"}], "message": {"text": "nested"},
            "user_profile": {"name": "someone"}, "action_token": "unused"
        });
        assert_eq!(
            body(&event),
            json!({
                "type": "message", "files": [{"id": "F1"}], "attachments": [true]
            })
        );
        assert_eq!(body(&json!({"attachments": []})), json!({}));
        assert_eq!(body(&json!({"file": {}})), json!({"attachments": [true]}));
    }

    #[test]
    fn copilot_ids_work_in_the_menu_and_as_overrides() {
        let listed = runner_core::copilot::models();
        let id = runner_core::copilot::DEFAULT_MODEL;
        assert!(menu(&listed).unwrap().contains(id));
        let task = format!("model={id} Check");
        for choices in [&listed[..], &[]] {
            let picked = options(&task).unwrap().choice("gpt-test", choices).unwrap();
            assert_eq!(picked.model, id);
        }
        for wrong in ["model=copilot/", "model=copilot/a/b", "effort=copilot/high"] {
            assert!(options(wrong).is_err());
        }
    }

    #[test]
    fn a_model_is_chosen_by_its_id_or_part_of_it_outside_code() {
        let parsed = options("Fix `model=no` model=Opus today").unwrap();
        assert_eq!(parsed.model, Some("Opus"));
        assert_eq!(parsed.task, "Fix `model=no` today");
        for wrong in ["model= x", "model=a model=b x", "model=a/b x"] {
            assert!(options(wrong).is_err(), "{wrong}");
        }
        let known = [
            "gpt-6.2-sol",
            "claude-opus-4-8",
            "claude-opus-4-6",
            "gpt-Lab",
        ]
        .map(String::from);
        let model = |given| model(given, &known);
        assert_eq!(model("Opus").unwrap(), "claude-opus-4-8");
        assert_eq!(model("claude-opus-4-6").unwrap(), "claude-opus-4-6");
        assert_eq!(model("gpt-6.2").unwrap(), "gpt-6.2-sol");
        assert_eq!(model("lab").unwrap(), "gpt-Lab");
        assert_eq!(model("claude-new-1").unwrap(), "claude-new-1");
        assert_eq!(model("op"), None);
    }

    #[test]
    fn an_effort_is_for_the_requested_model_or_the_default_one() {
        use runner_core::model::Level;

        let listed = [ModelChoice {
            id: "claude-new".into(),
            levels: vec![Level {
                effort: "deep_thought".into(),
                ..Level::default()
            }],
            ..ModelChoice::default()
        }];
        for wrong in ["effort=", "effort=high effort=low", "effort=../bad"] {
            assert!(options(wrong).is_err(), "{wrong}");
        }
        let params = options("Try `effort=low` effort=DEEP_THOUGHT here").unwrap();
        assert_eq!(params.task, "Try `effort=low` here");
        let chosen = params.choice("claude-new", &listed).unwrap();
        assert_eq!(chosen.effort.as_deref(), Some("deep_thought"));
        let choose = |text| options(text).unwrap().choice("gpt-test", &listed);
        assert!(choose("model=new effort=low").is_err());
        assert_eq!(choose("model=new effort=default").unwrap().effort, None);
        assert_eq!(choose("model=new").unwrap().effort, None);
        assert_eq!(
            choose("model=gpt-unlisted effort=fast")
                .unwrap()
                .effort
                .as_deref(),
            Some("fast")
        );
    }
}
