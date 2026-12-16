//! Which pods' tokens the server takes, and how often it asks Kubernetes.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use api::{Code, Runner, pod};
use futures_util::future::BoxFuture;
use server::{FakeReviews, Pods, Review, Reviewer, fake_token};

const NAMESPACE: &str = "runners";
const ACCOUNT: &str = "grateful-runner";

fn runner() -> Runner {
    Runner {
        run: "01a27e7b-8bb0-77a5-ba49-ff5ec21e8e08".into(),
        attempt: 3,
    }
}

#[tokio::test]
async fn only_a_runners_pod_with_a_token_for_the_server_is_taken() {
    let pods = Pods::new(FakeReviews, NAMESPACE, ACCOUNT);
    let name = pod::name(&runner());
    let good = fake_token(pod::AUDIENCE, NAMESPACE, ACCOUNT, &name);
    assert_eq!(pods.runner(&good).await.unwrap(), runner());
    for bad in [
        fake_token("https://kubernetes.default.svc", NAMESPACE, ACCOUNT, &name),
        fake_token(pod::AUDIENCE, "default", ACCOUNT, &name),
        fake_token(pod::AUDIENCE, NAMESPACE, "default", &name),
        fake_token(pod::AUDIENCE, NAMESPACE, ACCOUNT, "grateful-server-0"),
        fake_token(pod::AUDIENCE, NAMESPACE, ACCOUNT, &name.to_uppercase()),
        String::new(),
        "x".repeat(20_000),
    ] {
        assert_eq!(
            pods.runner(&bad).await.unwrap_err().code,
            Code::Unauthorized,
            "{bad}"
        );
    }
}

/// Counts the reviews it is asked for, and can fail them.
#[derive(Clone, Default)]
struct Counting(Arc<(AtomicUsize, AtomicBool)>);

impl Reviewer for Counting {
    fn review<'a>(&'a self, token: &'a str) -> BoxFuture<'a, anyhow::Result<Option<Review>>> {
        self.0.0.fetch_add(1, Ordering::Relaxed);
        let failing = self.0.1.load(Ordering::Relaxed);
        Box::pin(async move {
            anyhow::ensure!(!failing, "the cluster is out of reach");
            FakeReviews.review(token).await
        })
    }
}

#[tokio::test]
async fn a_review_is_kept_a_while_and_a_failed_one_not_at_all() {
    let counting = Counting::default();
    let pods = Pods::new(counting.clone(), NAMESPACE, ACCOUNT);
    let reviews = || counting.0.0.load(Ordering::Relaxed);
    let good = fake_token(pod::AUDIENCE, NAMESPACE, ACCOUNT, &pod::name(&runner()));
    let bad = fake_token("other", NAMESPACE, ACCOUNT, &pod::name(&runner()));
    for _ in 0..3 {
        assert!(pods.runner(&good).await.is_ok());
        assert!(pods.runner(&bad).await.is_err());
    }
    assert_eq!(reviews(), 2);

    counting.0.1.store(true, Ordering::Relaxed);
    let other = fake_token(pod::AUDIENCE, NAMESPACE, ACCOUNT, "run-x-1");
    for _ in 0..2 {
        let failed = pods.runner(&other).await.unwrap_err();
        assert_eq!(failed.code, Code::Unavailable);
    }
    assert_eq!(reviews(), 4);
    // What was reviewed before still holds.
    assert!(pods.runner(&good).await.is_ok());
    assert_eq!(reviews(), 4);
}
