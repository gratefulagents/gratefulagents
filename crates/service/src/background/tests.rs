use super::*;
use rig_core::test_utils::SequencedHttpClient;

/// The same build takes over, including a launch sent just as the old
/// helper discovers the loss. The test process itself may have no bootstrap.
#[tokio::test]
async fn a_disconnected_helper_is_replaced_and_the_watch_goes_on() -> Result<()> {
    static LOST: AtomicBool = AtomicBool::new(false);
    let home = tempfile::tempdir()?;
    let http = || DynHttpClient::new(SequencedHttpClient::default());
    let helpers = Arc::new(Mutex::new(Vec::new()));
    let start = {
        let helpers = helpers.clone();
        let dir = home.path().to_owned();
        move || {
            let mut helpers = lock(&helpers);
            let lost: fn() -> bool = if helpers.is_empty() {
                || LOST.load(Ordering::Relaxed)
            } else {
                || false
            };
            let dir = dir.clone();
            helpers.push(tokio::spawn(async move {
                serve_inner(
                    &dir,
                    http(),
                    Duration::from_secs(2),
                    Box::new(|_, _| None),
                    None,
                    Door::default(),
                    lost,
                )
                .await
            }));
            Ok(())
        }
    };
    let app = Service::attach(home.path(), http(), start).await?;
    let background = app.0.background.as_ref().unwrap();
    let mut list = app.watch_runs();
    let wait = Duration::from_secs(10);
    assert_eq!(tokio::time::timeout(wait, list.recv()).await?, Some(vec![]));
    // Another request is still pending when the session dies.
    let pending = UnixStream::connect(home.path().join(SOCKET)).await?;
    background
        .ask(Request::Hello {
            built: 0,
            can_restart: true,
        })
        .await?;
    LOST.store(true, Ordering::Relaxed);
    // A missing run is a no-op, but only once the new helper accepts it.
    let launch = background.call(Request::Launch {
        run: "missing".into(),
        stopped: false,
    });
    tokio::pin!(launch);
    assert!(
        tokio::time::timeout(SETTLED + AGAIN, &mut launch)
            .await
            .is_err()
    );
    assert_eq!(lock(&helpers).len(), 1);
    drop(pending);
    tokio::time::timeout(wait, launch).await??;
    assert_eq!(lock(&helpers).len(), 2);
    assert_eq!(tokio::time::timeout(wait, list.recv()).await?, Some(vec![]));
    drop(list);
    let helpers = std::mem::take(&mut *lock(&helpers));
    for helper in helpers {
        tokio::time::timeout(wait, helper).await???;
    }
    Ok(())
}
