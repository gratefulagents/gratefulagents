//! Check a proposed setup without starting a second Socket Mode listener.

use std::collections::HashSet;
use std::time::Duration;

use api::slack::{Channel, Check, Person};
use api::{Code, Error};
use futures_util::future::try_join_all;
use serde_json::{Value, json};
use tokio::time::timeout;

use crate::web::{Failure, internal_channel};
use crate::{Web, field, identifier};

pub const CHANNEL_REPOS: &str = "Choose each channel’s repository from those it can work on.";

/// A new OAuth grant must match the bot's workspace and the verified owner.
/// Keeping or removing it must work even if Slack has revoked the token.
pub async fn personal(
    web: &Web,
    check: &Check,
    change: Option<String>,
    saved: Option<String>,
) -> api::Result<Option<String>> {
    const WRONG: &str = "Sign in as the Slack owner in this workspace.";
    let Some(token) = change else {
        return Ok(saved);
    };
    if token.is_empty() {
        return Ok(None);
    }
    if check.owner.is_empty()
        || !token.starts_with("xoxp-")
        || token.len() > 4096
        || !token.bytes().all(|b| b.is_ascii_graphic())
    {
        return Err(invalid(WRONG));
    }
    let auth = web
        .request("auth.test", &token, json!({}), false)
        .await
        .map_err(failed(WRONG))?;
    if auth["team_id"] != check.team
        || auth["user_id"] != check.owner
        || !field(&auth, "bot_id").is_empty()
    {
        return Err(invalid(WRONG));
    }
    Ok(Some(token))
}

fn invalid(message: &'static str) -> Error {
    Error::new(Code::BadRequest, message)
}

fn failed(message: &'static str) -> impl FnOnce(anyhow::Error) -> Error {
    move |error| match error.downcast_ref() {
        Some(Failure::Retry) => Error::new(
            Code::Unavailable,
            "Slack is limiting requests. Try again in a minute.",
        ),
        Some(Failure::Unreachable) => Error::new(
            Code::Unavailable,
            "Couldn’t reach Slack. Check the network and try again.",
        ),
        _ => invalid(message),
    }
}

// A save can do both checks in the same desktop request.
async fn bounded<T>(task: impl Future<Output = api::Result<T>>) -> api::Result<T> {
    timeout(Duration::from_secs(12), task).await.map_err(|_| {
        Error::new(
            Code::Unavailable,
            "Slack took too long to respond. Try again.",
        )
    })?
}

/// With no owner yet, check the app alone. A save always names one.
pub async fn check(web: &Web, owner: &str, socket: bool, discover: bool) -> api::Result<Check> {
    bounded(async {
        let mut check = app(web).await?;
        if !owner.is_empty() || !discover {
            identify(web, owner, &mut check).await?;
        }
        if socket {
            let mut socket = web.open_socket(&check.app_id).await.map_err(failed(
                "Enable Socket Mode and use an app token with connections:write from the same app as the bot token.",
            ))?;
            let _ = socket.close(None).await;
        }
        if discover {
            let team = check.team.clone();
            let (people, joined) = tokio::join!(people(web, &team), joined(web, &mut check));
            joined?;
            check.people = people;
        }
        Ok(check)
    })
    .await
}

async fn app(web: &Web) -> api::Result<Check> {
    const BOT: &str = "Check the Slack bot token and install the app in your workspace.";

    let auth = web
        .call("auth.test", json!({}))
        .await
        .map_err(failed(BOT))?;
    let team = field(&auth, "team_id");
    let workspace = field(&auth, "team").trim();
    // The runtime identifies the bot by its member ID, not the ID for bots.info.
    let bot_id = field(&auth, "user_id");
    let bot = field(&auth, "bot_id");
    if !identifier(team, "T") || !identifier(bot_id, "UW") || !identifier(bot, "B") {
        return Err(invalid(BOT));
    }
    let info = web
        .bot_read("bots.info", json!({"bot":bot}))
        .await
        .map_err(failed(
            "Can't identify the Slack app. Check the bot's users:read permission.",
        ))?;
    let info = &info["bot"];
    let app_id = field(info, "app_id");
    if !identifier(app_id, "A")
        || info["deleted"] == true
        || info["id"].as_str().is_some_and(|id| id != bot)
        || info["user_id"].as_str().is_some_and(|id| id != bot_id)
    {
        return Err(invalid(BOT));
    }
    let workspace = if workspace.is_empty() {
        team
    } else {
        workspace
    };
    Ok(Check {
        team: team.into(),
        workspace: workspace.into(),
        app_id: app_id.into(),
        bot_id: bot_id.into(),
        ..Check::default()
    })
}

// Not a guest, a bot or someone from another workspace.
fn member(user: &Value, team: &str) -> bool {
    let profile = &user["profile"];
    // is_app_user means the person authorized this app. It isn't a bot flag.
    identifier(field(user, "id"), "UW")
        && user["id"] != "USLACKBOT"
        && user["team_id"] == team
        && user["is_bot"] == false
        && field(profile, "bot_id").is_empty()
        && ![
            "deleted",
            "suspended",
            "is_forgotten",
            "is_invited_user",
            "is_profile_only_user",
            "is_workflow_bot",
            "is_agentforce_bot",
            "is_sidekick_bot",
            "is_stranger",
            "is_external",
            "is_restricted",
            "is_ultra_restricted",
        ]
        .into_iter()
        .any(|flag| user[flag] == true || profile[flag] == true)
}

fn first<'a>(names: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
    names
        .into_iter()
        .map(str::trim)
        .find(|name| !name.is_empty())
}

async fn identify(web: &Web, owner: &str, check: &mut Check) -> api::Result<()> {
    const OWNER: &str =
        "Use the member ID of an active person in this workspace, not a guest or bot.";
    const USER: &str = "The Slack user token must belong to the owner in this workspace.";
    const DM: &str = "The bot couldn't open a DM with the owner. Check its im:write permission.";

    if !identifier(owner, "UW") || owner == check.bot_id {
        return Err(invalid(OWNER));
    }
    let found = web
        .bot_read("users.info", json!({"user":owner}))
        .await
        .map_err(failed(OWNER))?;
    let user = &found["user"];
    if user["id"] != owner || !member(user, &check.team) {
        return Err(invalid(OWNER));
    }
    if web.user.is_some() {
        let auth = web
            .as_owner("auth.test", json!({}))
            .await
            .map_err(failed(USER))?;
        if auth["team_id"] != check.team || auth["user_id"] != owner {
            return Err(invalid(USER));
        }
    }
    let dm = web
        .call("conversations.open", json!({"users":owner}))
        .await
        .map_err(failed(DM))?;
    if !identifier(field(&dm["channel"], "id"), "D") {
        return Err(invalid(DM));
    }
    let profile = &user["profile"];
    let name = first([
        field(profile, "display_name"),
        field(profile, "real_name"),
        field(user, "real_name"),
    ]);
    check.owner = owner.into();
    check.owner_name = name.unwrap_or(owner).into();
    Ok(())
}

// Someone missing from the list can still give their member ID, so neither a
// large workspace nor a refusal gets in the way of the rest of the check.
async fn people(web: &Web, team: &str) -> Vec<Person> {
    let mut people = Vec::new();
    let mut seen = HashSet::new();
    let read = async {
        let mut args = json!({"limit":200});
        for _ in 0..10 {
            let Ok(page) = web.bot_read("users.list", args.clone()).await else {
                break;
            };
            for user in page["members"].as_array().into_iter().flatten() {
                let id = field(user, "id");
                if !member(user, team) || !seen.insert(id.to_owned()) {
                    continue;
                }
                let profile = &user["profile"];
                let shown = field(profile, "display_name");
                let name = first([
                    field(profile, "real_name"),
                    field(user, "real_name"),
                    shown,
                    field(user, "name"),
                ])
                .unwrap_or(id);
                let handle = first([shown, field(user, "name")])
                    .filter(|handle| *handle != name)
                    .unwrap_or_default();
                people.push(Person {
                    id: id.into(),
                    name: name.into(),
                    handle: handle.into(),
                });
            }
            let next = field(&page["response_metadata"], "next_cursor");
            if next.is_empty() || args["cursor"] == next {
                break;
            }
            args["cursor"] = json!(next);
        }
    };
    let _ = timeout(Duration::from_secs(5), read).await;
    people.sort_by_cached_key(|p| p.name.to_lowercase());
    people
}

// With no `user` argument Slack lists the bot's memberships, omitting is_member.
async fn joined(web: &Web, check: &mut Check) -> api::Result<()> {
    const LIST: &str =
        "Can't list Slack channels. Check the bot's channels:read and groups:read permissions.";
    let mut args =
        json!({"types":"public_channel,private_channel", "exclude_archived":true, "limit":200});
    let mut seen = HashSet::new();
    for _ in 0..5 {
        let page = web
            .bot_read("users.conversations", args.clone())
            .await
            .map_err(failed(LIST))?;
        for info in page["channels"].as_array().ok_or_else(|| invalid(LIST))? {
            let id = field(info, "id");
            let name = field(info, "name").trim();
            let Some(private) = info["is_private"].as_bool() else {
                continue;
            };
            if identifier(id, "CG")
                && !name.is_empty()
                && internal_channel(info)
                && seen.insert(id.to_owned())
            {
                check.channels.push(Channel {
                    id: id.into(),
                    name: name.into(),
                    private,
                });
            }
        }
        let next = field(&page["response_metadata"], "next_cursor");
        check.more = !next.is_empty();
        if !check.more || args["cursor"] == next {
            break;
        }
        args["cursor"] = json!(next);
    }
    check.channels.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(())
}

// Recheck every selection, including IDs beyond the discovery page limit.
pub async fn channels(web: &Web, ids: &[String]) -> api::Result<Vec<Channel>> {
    const CHANNEL: &str = "Choose active internal Slack channels and invite the bot to each one.";
    bounded(async {
        let mut channels = Vec::new();
        for batch in ids.chunks(4) {
            let checked = try_join_all(batch.iter().map(|id| web.internal(id)))
                .await
                .map_err(failed(CHANNEL))?;
            for info in checked {
                if info["is_member"] != true {
                    return Err(invalid(CHANNEL));
                }
                if let Some(name) = info["name"].as_str().filter(|n| !n.is_empty()) {
                    channels.push(Channel {
                        id: field(&info, "id").into(),
                        name: name.into(),
                        private: info["is_private"] == true,
                    });
                }
            }
        }
        Ok(channels)
    })
    .await
}

#[cfg(test)]
mod tests {
    use axum::Router;
    use axum::body::Bytes;
    use axum::http::{HeaderMap, Uri};
    use futures_util::{SinkExt, StreamExt};
    use serde_json::Value;
    use tokio::net::TcpListener;
    use tokio_tungstenite::{accept_async, tungstenite::Message};

    use super::*;

    async fn fake(edit: impl Fn(&str, &str, &mut Value) + Clone + Send + Sync + 'static) -> Web {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut web = Web::new("xapp-fake".into(), "xoxb-fake".into(), None).unwrap();
        web.base = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new().fallback(move |uri: Uri, headers: HeaderMap, body: Bytes| {
            let method = uri.path().trim_start_matches('/');
            let query = uri.query().unwrap_or_default();
            let body: Value = serde_json::from_slice(&body).unwrap_or_default();
            let auth = headers["authorization"].to_str().unwrap();
            let mut reply = match (method, auth) {
                ("auth.test", "Bearer xoxb-fake") => json!({"ok":true, "team":"Workshop", "team_id":"T1", "user_id":"UB", "bot_id":"B1"}),
                ("auth.test", "Bearer xoxp-fake") => json!({"ok":true, "team_id":"T1", "user_id":"U1"}),
                ("bots.info", "Bearer xoxb-fake") if query == "bot=B1" => json!({"ok":true, "bot":{"app_id":"A1"}}),
                ("users.info", "Bearer xoxb-fake") if query == "user=U1" => json!({"ok":true, "user":{
                    "id":"U1", "team_id":"T1", "is_bot":false, "is_app_user":true,
                    "profile":{"display_name":"Ada"}
                }}),
                ("users.list", "Bearer xoxb-fake") => json!({"ok":true, "members":[]}),
                ("conversations.open", "Bearer xoxb-fake") if body["users"] == "U1" => json!({"ok":true, "channel":{"id":"D1"}}),
                ("apps.connections.open", "Bearer xapp-fake") => json!({"ok":true}),
                ("users.conversations", "Bearer xoxb-fake") if query.contains("exclude_archived=true")
                    && query.contains("types=public_channel%2Cprivate_channel") && !query.contains("user=") => json!({"ok":true}),
                ("conversations.info", "Bearer xoxb-fake") => json!({"ok":true, "channel":{
                    "id":query.strip_prefix("channel="), "is_ext_shared":false, "is_member":true, "is_archived":false
                }}),
                _ => json!({"ok":false}),
            };
            edit(method, query, &mut reply);
            async move { reply.to_string() }
        });
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        web
    }

    #[tokio::test]
    async fn runtime_identity_checks_the_configured_team_and_optional_owner_token() {
        let mut web = fake(|method, _, _| {
            assert_ne!(method, "users.info");
        })
        .await;
        let identity = web.identity("U1", "T1").await.unwrap();
        assert_eq!(identity.im, "D1");
        assert_eq!(identity.app_id, "A1");
        assert_eq!(identity.bot_id, "UB");
        assert_eq!(identity.workspace, "Workshop");
        assert!(web.identity("U1", "T2").await.is_err());

        web.user = Some("xoxp-fake".into());
        web.identity("U1", "T1").await.unwrap();
    }

    #[tokio::test]
    async fn discovers_the_bot_and_only_its_internal_channels_across_pages() {
        let mut web = fake(|method, query, reply| {
            if method != "users.conversations" { return; }
            if query.contains("cursor=next%3D") {
                reply["channels"] = json!([
                    {"id":"G2", "name":"alpha", "is_private":true, "is_ext_shared":false},
                    {"id":"C1", "name":"beta", "is_private":false, "is_ext_shared":false}
                ]);
            } else {
                reply["channels"] = json!([
                    {"id":"C1", "name":"beta", "is_private":false, "is_ext_shared":false},
                    {"id":"C2", "name":"partner", "is_private":false, "is_ext_shared":true},
                    {"id":"C3", "name":"old", "is_private":false, "is_ext_shared":false, "is_archived":true},
                    {"id":"G1", "name":"dm", "is_private":true, "is_ext_shared":false, "is_mpim":true}
                ]);
                reply["response_metadata"] = json!({"next_cursor":"next="});
            }
        }).await;
        web.user = Some("xoxp-fake".into());
        let result = check(&web, "U1", false, true).await.unwrap();
        assert_eq!(result.team, "T1");
        assert_eq!(result.workspace, "Workshop");
        assert_eq!(result.owner_name, "Ada");
        assert_eq!(result.bot_id, "UB");
        assert_eq!(result.app_id, "A1");
        assert!(!result.more);
        assert_eq!(
            result.channels,
            [
                Channel {
                    id: "G2".into(),
                    name: "alpha".into(),
                    private: true
                },
                Channel {
                    id: "C1".into(),
                    name: "beta".into(),
                    private: false
                },
            ]
        );
    }

    #[tokio::test]
    async fn empty_pages_with_more_cursors_are_bounded() {
        let web = fake(|method, query, reply| {
            if method == "users.conversations" {
                let cursor = if query.contains("cursor=a") { "b" } else { "a" };
                reply["channels"] = json!([]);
                reply["response_metadata"] = json!({"next_cursor":cursor});
            }
        })
        .await;
        assert!(check(&web, "U1", false, true).await.unwrap().more);
    }

    #[tokio::test]
    async fn without_an_owner_it_lists_the_people_who_could_be_one() {
        let person = |id: &str, name: &str, shown: &str| {
            json!({"id":id, "team_id":"T1", "is_bot":false, "name":"username",
                   "profile":{"real_name":name, "display_name":shown}})
        };
        let with = |flag: &str, value: Value| {
            let mut other = person("U9", "Nobody", "");
            other[flag] = value;
            other
        };
        let others = [
            with("deleted", json!(true)),
            with("is_bot", json!(true)),
            with("is_restricted", json!(true)),
            with("team_id", json!("T2")),
            with("id", json!("USLACKBOT")),
        ];
        let web = fake(move |method, query, reply| match method {
            "users.info" | "conversations.open" => panic!("nobody was chosen"),
            "users.list" if query.contains("cursor=next") => {
                reply["members"] = json!([person("U2", "ada Lovelace", "Ada Lovelace")]);
            }
            "users.list" => {
                let mut members = vec![person("U3", "Grace Hopper", "grace")];
                members.extend(others.clone());
                reply["members"] = json!(members);
                reply["response_metadata"] = json!({"next_cursor":"next"});
            }
            "users.conversations" => {
                reply["channels"] = json!([
                    {"id":"C1", "name":"general", "is_private":false, "is_ext_shared":false}
                ]);
            }
            _ => {}
        })
        .await;
        let found = check(&web, "", false, true).await.unwrap();
        assert_eq!((&*found.team, &*found.owner), ("T1", ""));
        assert_eq!(found.channels.len(), 1);
        let people: Vec<_> = found
            .people
            .iter()
            .map(|p| (&*p.id, &*p.name, &*p.handle))
            .collect();
        assert_eq!(
            people,
            [
                ("U2", "ada Lovelace", "Ada Lovelace"),
                ("U3", "Grace Hopper", "grace")
            ]
        );
        // Saving checks without discovering anything, and needs the owner.
        assert!(check(&web, "", false, false).await.is_err());
    }

    #[tokio::test]
    async fn a_refused_list_of_people_does_not_fail_the_check() {
        let web = fake(|method, _, reply| {
            if method == "users.list" {
                *reply = json!({"ok":false, "error":"limit_required"});
            } else if method == "users.conversations" {
                reply["channels"] = json!([]);
            }
        })
        .await;
        let found = check(&web, "", false, true).await.unwrap();
        assert!(found.people.is_empty() && found.workspace == "Workshop");
    }

    #[tokio::test]
    async fn refuses_ineligible_owners_wrong_user_tokens_and_failed_dms() {
        for flag in [
            "deleted",
            "is_bot",
            "is_stranger",
            "is_external",
            "is_restricted",
        ] {
            let web = fake(move |method, _, reply| {
                if method == "users.info" {
                    reply["user"][flag] = json!(true);
                }
            })
            .await;
            assert!(check(&web, "U1", false, false).await.is_err(), "{flag}");
        }
        for key in ["team_id", "user_id"] {
            let mut web = fake(move |_, _, reply| {
                if reply["user_id"] == "U1" {
                    reply[key] = json!("OTHER");
                }
            })
            .await;
            web.user = Some("xoxp-fake".into());
            assert!(check(&web, "U1", false, false).await.is_err());
            assert!(web.identity("U1", "T1").await.is_err());
        }
        let web = fake(|method, _, reply| {
            if method == "conversations.open" {
                *reply = json!({"ok":false, "error":"xoxb-fake https://private.example"});
            }
        })
        .await;
        let error = check(&web, "U1", false, false).await.unwrap_err();
        assert!(error.message.contains("DM"));
        assert!(!error.message.contains("xoxb") && !error.message.contains("https:"));
    }

    #[tokio::test]
    async fn saving_requires_positive_membership_and_rechecks_each_channel() {
        let web = fake(|method, query, reply| {
            if method != "conversations.info" {
                return;
            }
            let channel = &mut reply["channel"];
            match query {
                "channel=C2" => channel["is_member"] = json!(false),
                "channel=C3" => {
                    channel.as_object_mut().unwrap().remove("is_member");
                }
                "channel=C4" => channel["is_ext_shared"] = json!(true),
                "channel=C5" => channel["is_pending_ext_shared"] = json!(true),
                "channel=C6" => channel["is_archived"] = json!(true),
                "channel=C7" => channel["id"] = json!("C1"),
                _ => (),
            }
        })
        .await;
        channels(&web, &["C1".into(), "G1".into()]).await.unwrap();
        for id in ["C2", "C3", "C4", "C5", "C6", "C7", "D1"] {
            assert!(
                channels(&web, &["C1".into(), id.into()]).await.is_err(),
                "{id}"
            );
        }
    }

    #[tokio::test]
    async fn only_accepts_the_bots_hello_then_closes_without_listening() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "ws://{}/socket?ticket=secret",
            listener.local_addr().unwrap()
        );
        let web = fake(move |method, _, reply| {
            if method == "apps.connections.open" {
                reply["url"] = json!(url);
            }
        })
        .await;
        for app in ["A1", "A2"] {
            let peer = async {
                let (stream, _) = listener.accept().await.unwrap();
                let mut socket = accept_async(stream).await.unwrap();
                let hello = json!({"type":"hello", "connection_info":{"app_id":app}});
                socket.send(Message::text(hello.to_string())).await.unwrap();
                socket.next().await
            };
            let (result, frame) = timeout(Duration::from_secs(3), async {
                tokio::join!(check(&web, "U1", true, false), peer)
            })
            .await
            .unwrap();
            if app == "A1" {
                assert!(result.unwrap().channels.is_empty());
                assert!(matches!(frame, Some(Ok(Message::Close(_)))));
            } else {
                let error = result.unwrap_err();
                assert!(!error.message.contains("secret") && !error.message.contains("ws://"));
            }
        }
    }
}
