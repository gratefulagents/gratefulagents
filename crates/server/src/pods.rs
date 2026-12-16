//! Which runner a pod is, by its token: Kubernetes says, in a TokenReview.

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use api::pod::AUDIENCE;
use api::{Code, Error, Result, Runner};
use futures_util::future::BoxFuture;
use k8s_openapi::api::authentication::v1::TokenReview;
use kube::Api;
use kube::api::PostParams;
use tracing::warn;

use crate::{digest, lock};

/// What Kubernetes says of a token it takes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Review {
    /// Those of the token's audiences that it was asked about.
    pub audiences: Vec<String>,
    pub username: String,
    pub extra: BTreeMap<String, Vec<String>>,
}

/// Asks the cluster about a pod's token: [`TokenReviews`], or in tests
/// `FakeReviews`.
pub trait Reviewer: Send + Sync + 'static {
    /// What the cluster says of `token`, asked about [`AUDIENCE`]. None if
    /// it does not take the token.
    fn review<'a>(&'a self, token: &'a str) -> BoxFuture<'a, anyhow::Result<Option<Review>>>;
}

/// Where a review names the pod a token was made for.
const POD_NAME: &str = "authentication.kubernetes.io/pod-name";
/// How long a review holds. Reviews are slow and a runner calls often, but
/// a deleted pod's token stops passing review, and its access should end
/// soon after. Whether its runner is still in charge is checked anyway.
const REVIEWED_FOR: Duration = Duration::from_secs(10);
const REMEMBERED: usize = 4096;

/// Tells pods' tokens apart: only those for [`AUDIENCE`], from the runners'
/// service account in their namespace, for a pod named as a runner's.
pub struct Pods {
    reviewer: Box<dyn Reviewer>,
    /// The runners' service account, as a review names it.
    username: String,
    /// Reviews by the token's digest.
    reviews: Mutex<HashMap<[u8; 32], Reviewed>>,
}

/// When a token was reviewed, and whose it turned out to be.
type Reviewed = (Instant, Option<Runner>);

impl Pods {
    pub fn new(reviewer: impl Reviewer, namespace: &str, account: &str) -> Self {
        Self {
            reviewer: Box::new(reviewer),
            username: format!("system:serviceaccount:{namespace}:{account}"),
            reviews: Mutex::default(),
        }
    }

    /// The runner whose pod holds `token`.
    pub async fn runner(&self, token: &str) -> Result<Runner> {
        let unknown = || Error::new(Code::Unauthorized, "The server does not know this token.");
        if token.is_empty() || token.len() > 16 << 10 {
            return Err(unknown());
        }
        let key = digest(token);
        if let Some((at, runner)) = lock(&self.reviews).get(&key)
            && at.elapsed() < REVIEWED_FOR
        {
            return runner.clone().ok_or_else(unknown);
        }
        let review = self.reviewer.review(token).await.map_err(|error| {
            warn!("could not review a pod's token: {error:#}");
            let message = "The server could not check this token just now.";
            Error::new(Code::Unavailable, message)
        })?;
        let runner = review.and_then(|review| self.runner_of(review));
        let mut reviews = lock(&self.reviews);
        if reviews.len() >= REMEMBERED {
            reviews.retain(|_, (at, _)| at.elapsed() < REVIEWED_FOR);
            if reviews.len() >= REMEMBERED {
                reviews.clear();
            }
        }
        reviews.insert(key, (Instant::now(), runner.clone()));
        runner.ok_or_else(unknown)
    }

    fn runner_of(&self, review: Review) -> Option<Runner> {
        // A cluster may not check audiences itself; this one must hold.
        if !review.audiences.iter().any(|audience| audience == AUDIENCE)
            || review.username != self.username
        {
            return None;
        }
        match review.extra.get(POD_NAME)?.as_slice() {
            [name] => api::pod::runner(name),
            _ => None,
        }
    }
}

/// Reviews through the Kubernetes API. The server's service account needs
/// to be allowed to create `tokenreviews`.
pub struct TokenReviews(kube::Client);

impl TokenReviews {
    pub fn new(client: kube::Client) -> Self {
        Self(client)
    }
}

impl Reviewer for TokenReviews {
    fn review<'a>(&'a self, token: &'a str) -> BoxFuture<'a, anyhow::Result<Option<Review>>> {
        Box::pin(async move {
            // A service account's token is a JWT; nothing else is worth
            // asking about.
            let part = |part: &str| {
                let base64url = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
                !part.is_empty() && part.bytes().all(base64url)
            };
            if token.split('.').count() != 3 || !token.split('.').all(part) {
                return Ok(None);
            }
            let reviews: Api<TokenReview> = Api::all(self.0.clone());
            // As JSON, because the spec's types differ between the versions
            // of Kubernetes that k8s-openapi can be built for.
            let spec = serde_json::json!({"token": token, "audiences": [AUDIENCE]});
            let asked = TokenReview {
                spec: serde_json::from_value(spec)?,
                ..TokenReview::default()
            };
            let reviewed = reviews.create(&PostParams::default(), &asked).await?;
            let status = reviewed.status.unwrap_or_default();
            if status.authenticated != Some(true) {
                return Ok(None);
            }
            let user = status.user.unwrap_or_default();
            Ok(Some(Review {
                audiences: status.audiences.unwrap_or_default(),
                username: user.username.unwrap_or_default(),
                extra: user.extra.unwrap_or_default(),
            }))
        })
    }
}

/// For tests: takes a [`fake_token`] at its word. Like a cluster that does
/// not check audiences, it says which the token names, so that the server's
/// own check is what refuses one for another audience.
#[cfg(feature = "testing")]
pub struct FakeReviews;

/// A token [`FakeReviews`] takes as `pod`'s, made for `audience`, from
/// `account` in `namespace`.
#[cfg(feature = "testing")]
pub fn fake_token(audience: &str, namespace: &str, account: &str, pod: &str) -> String {
    format!("fake|{audience}|system:serviceaccount:{namespace}:{account}|{pod}")
}

#[cfg(feature = "testing")]
impl Reviewer for FakeReviews {
    fn review<'a>(&'a self, token: &'a str) -> BoxFuture<'a, anyhow::Result<Option<Review>>> {
        Box::pin(async move {
            let parts: Vec<&str> = token.split('|').collect();
            let ["fake", audience, username, pod] = parts[..] else {
                return Ok(None);
            };
            Ok(Some(Review {
                audiences: vec![audience.into()],
                username: username.into(),
                extra: BTreeMap::from([(POD_NAME.into(), vec![pod.into()])]),
            }))
        })
    }
}
