use std::time::Duration;

use anyhow::{Context, Result, anyhow, ensure};
use jiff::Timestamp;
use rig_core::http_client::{Bytes, DynHttpClient, HttpClientExt as _};
use serde_json::Value;

use crate::model::{Allowance, Limits, Window};

/// Only the owner of the GitHub grant can ask. A model session won't do.
pub async fn limits(http: &DynHttpClient, github: &str) -> Result<Allowance> {
    ensure!(!github.trim().is_empty(), "Missing GitHub authorization.");
    let mut auth = http::HeaderValue::from_str(&format!("token {github}"))?;
    auth.set_sensitive(true);
    let request = http::Request::get("https://api.github.com/copilot_internal/user")
        .header("authorization", auth)
        .header("accept", "application/json")
        .header("x-github-api-version", "2025-05-01")
        .header("user-agent", "gratefulagents")
        .body(Bytes::new())?;
    // Neither the transport error nor GitHub's reply is safe to show.
    let read = async {
        let reply = http
            .send(request)
            .await
            .map_err(|_| anyhow!("Could not read the GitHub Copilot plan."))?;
        ensure!(
            reply.status().is_success(),
            "Could not read the GitHub Copilot plan."
        );
        let body = reply
            .into_body()
            .await
            .map_err(|_| anyhow!("Could not read GitHub's reply."))?;
        let said = serde_json::from_slice(&body).map_err(|_| anyhow!("Invalid GitHub reply."))?;
        usage(&said)
    };
    tokio::time::timeout(Duration::from_secs(10), read)
        .await
        .context("GitHub Copilot usage check timed out.")?
}

fn number(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.parse().ok())
        .filter(|n| n.is_finite())
}

fn reset(value: &Value) -> Option<i64> {
    let seconds = value.as_i64().or_else(|| value.as_str()?.parse().ok());
    if let Some(seconds) = seconds.filter(|&n| n > 0) {
        return Timestamp::from_second(seconds)
            .ok()
            .map(Timestamp::as_second);
    }
    let date = value.as_str()?;
    let time = date.parse::<Timestamp>().or_else(|_| {
        // Older plans only give the UTC day.
        format!("{date}T00:00:00Z").parse::<Timestamp>()
    });
    time.ok().map(Timestamp::as_second)
}

fn percent_left(said: &Value, key: &str) -> Option<f64> {
    let quota = &said["quota_snapshots"][key];
    if quota.is_null() {
        // Legacy Free plans give remaining counts separately from totals.
        let total = number(&said["monthly_quotas"][key]).filter(|&n| n > 0.0)?;
        let left = number(&said["limited_user_quotas"][key])?;
        return Some(left / total * 100.0);
    }
    // On credit plans even a positive entitlement can have has_quota=false.
    let total = number(&quota["entitlement"]);
    if quota["unlimited"] == true
        || total.is_some_and(|n| n <= 0.0)
        || (total.is_none() && quota["has_quota"] == false)
    {
        return None;
    }
    // Counts may be rounded down even when a fraction remains.
    number(&quota["percent_remaining"]).or_else(|| {
        let left = number(&quota["quota_remaining"]).or_else(|| number(&quota["remaining"]))?;
        Some(left / total? * 100.0)
    })
}

fn usage(said: &Value) -> Result<Allowance> {
    ensure!(
        said["quota_snapshots"].is_object() || said["limited_user_quotas"].is_object(),
        "GitHub did not report Copilot usage."
    );
    let reset_date = [
        "quota_reset_date_utc",
        "quota_reset_date",
        "limited_user_reset_date",
    ]
    .into_iter()
    .find_map(|key| reset(&said[key]));
    let mut named = Vec::new();
    for key in ["premium_interactions", "chat", "completions"] {
        let Some(left) = percent_left(said, key) else {
            continue;
        };
        let quota = &said["quota_snapshots"][key];
        let credits = quota["token_based_billing"]
            .as_bool()
            .unwrap_or(said["token_based_billing"] == true);
        let name = match key {
            "premium_interactions" if credits => "AI credits",
            "premium_interactions" => "Premium requests",
            "chat" if credits => "Chat credits",
            "chat" => "Chat",
            _ => "Completions",
        };
        let window = Window {
            minutes: None,
            used_percent: (100.0 - left).clamp(0.0, 100.0),
            resets_at: reset(&quota["quota_reset_at"]).or(reset_date),
        };
        named.push((name.into(), window));
    }
    // A full category doesn't mean all models are blocked. Other categories
    // or additional paid usage may still be available.
    Ok(Allowance {
        limits: Limits {
            at: Timestamp::now().as_second(),
            ..Limits::default()
        },
        named,
        ..Allowance::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rig_core::test_utils::{MockHttpResponse, SequencedHttpClient};
    use serde_json::json;

    #[test]
    fn credits_use_the_reported_percentage_not_rounded_counts() {
        let left = usage(&json!({
            "copilot_plan": "business", "token_based_billing": true,
            "quota_reset_date_utc": "2027-01-01T00:00:00.000Z",
            "quota_reset_date": "2026-12-31",
            "quota_snapshots": {
                "premium_interactions": {
                    "has_quota": false, "entitlement": "1000", "remaining": 12,
                    "percent_remaining": 1.25, "quota_reset_at": 0
                },
                "chat": {"unlimited": true, "percent_remaining": 100},
                "completions": {"entitlement": -1, "percent_remaining": 0}
            }
        }))
        .unwrap();
        assert_eq!(left.named.len(), 1);
        let (name, window) = &left.named[0];
        assert_eq!(name, "AI credits");
        assert_eq!(window.used_percent, 98.75);
        assert_eq!(window.resets_at, Some(1_798_761_600));
        assert!(left.limits.at > 0);
        assert!(left.credits_left().is_none());
    }

    #[test]
    fn free_skips_disabled_premium_requests_and_respects_individual_resets() {
        let left = usage(&json!({
            "quota_reset_date_utc": "invalid", "quota_reset_date": "2027-01-01",
            "quota_snapshots": {
                "premium_interactions": {"entitlement": "0", "percent_remaining": 0},
                "chat": {"entitlement": 200, "quota_remaining": "50", "token_based_billing": true},
                "completions": {"percent_remaining": 100, "quota_reset_at": 1800000000}
            }
        }))
        .unwrap();
        let windows: Vec<_> = left
            .windows()
            .map(|(n, w)| (n, w.used_percent, w.resets_at))
            .collect();
        assert_eq!(
            windows,
            [
                ("Chat credits".to_owned(), 75.0, Some(1_798_761_600)),
                ("Completions".to_owned(), 0.0, Some(1_800_000_000)),
            ]
        );
    }

    #[test]
    fn legacy_free_needs_both_counts_and_never_divides_by_zero() {
        let left = usage(&json!({
            "monthly_quotas": {"chat": 50, "completions": 0},
            "limited_user_quotas": {"chat": 20, "completions": 0},
            "limited_user_reset_date": "2027-01-01"
        }))
        .unwrap();
        assert_eq!(left.named.len(), 1);
        assert_eq!(left.named[0].0, "Chat");
        assert_eq!(left.named[0].1.used_percent, 60.0);
        assert_eq!(left.named[0].1.resets_at, Some(1_798_761_600));
    }

    #[test]
    fn full_premium_requests_are_not_a_whole_plan_stop() {
        let left = usage(&json!({"quota_snapshots": {
            "premium_interactions": {"entitlement": 300, "remaining": 0, "overage_permitted": true}
        }}))
        .unwrap();
        assert_eq!(left.named[0].0, "Premium requests");
        assert_eq!(left.named[0].1.used_percent, 100.0);
        assert_eq!(left.named[0].1.resets_at, None);
        assert_eq!(left.reached(), None);
    }

    #[test]
    fn no_invented_usage_for_unlimited_or_incomplete_snapshots() {
        let left = usage(&json!({"quota_snapshots": {
            "premium_interactions": {"unlimited": true, "percent_remaining": 0},
            "chat": {"entitlement": 300, "percent_remaining": "NaN"},
            "completions": {"remaining": 0},
            "unrecognized": {"percent_remaining": 10}
        }}))
        .unwrap();
        assert!(left.windows().next().is_none());
        assert_eq!(left.reached(), None);
        assert!(usage(&json!({})).is_err());
    }

    #[tokio::test]
    async fn errors_never_repeat_github_replies_or_trigger_session_renewal() {
        let mock = SequencedHttpClient::new([
            MockHttpResponse::error(http::StatusCode::UNAUTHORIZED, "private-grant"),
            MockHttpResponse::success("private-grant"),
        ]);
        let http = DynHttpClient::new(mock.clone());
        let check = crate::model::limits(
            crate::Provider::Copilot,
            |_| async { panic!("usage must not ask for a session") },
            &http,
        );
        assert!(check.await.is_err());
        for _ in 0..2 {
            let error = limits(&http, "private-grant").await.unwrap_err();
            assert!(!format!("{error:#}").contains("private"));
        }
        let requests = mock.requests();
        assert_eq!(requests.len(), 2);
        for request in requests {
            assert_eq!(request.uri, "https://api.github.com/copilot_internal/user");
            assert_eq!(request.headers["authorization"], "token private-grant");
            assert!(request.headers["authorization"].is_sensitive());
            assert!(request.body.is_empty());
        }
    }
}
