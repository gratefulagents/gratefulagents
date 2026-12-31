use super::*;
use rig_core::test_utils::SequencedHttpClient;

/// With no app open, nobody else says which server has the sign-in.
#[tokio::test]
async fn the_server_set_up_is_asked_for_tokens_before_any_app_hands_it_over() -> Result<()> {
    let home = tempfile::tempdir()?;
    let store = crate::Credentials::new(home.path());
    let server = Server {
        address: "https://cloud.example".into(),
        install_token: "test-install".into(),
    };
    store.save_server(Some(&server)).await?;
    let (asked, mut asks) = mpsc::unbounded_channel();
    let tokens = move |server: &Server, _: &Login| {
        let _ = asked.send((server.address.clone(), server.install_token.clone()));
        None
    };
    let dir = home.path().to_owned();
    let serving = tokio::spawn(async move {
        let http = DynHttpClient::new(SequencedHttpClient::default());
        let (linger, tokens) = (Duration::ZERO, Box::new(tokens));
        let door = Door::default();
        serve_inner(&dir, http, linger, tokens, Some(store), door, || false).await
    });
    assert!(!tokio::time::timeout(Duration::from_secs(10), serving).await???);
    for _ in runner_core::Provider::ALL {
        let asked = asks.recv().await.context("nobody was asked")?;
        assert_eq!(
            asked,
            (server.address.clone(), server.install_token.clone())
        );
    }
    Ok(())
}

#[test]
fn only_a_newer_build_is_put_in_place() -> Result<()> {
    let home = tempfile::tempdir()?;
    let program = program(home.path());
    std::fs::create_dir(home.path().join("bin"))?;
    let put = |made: std::time::SystemTime| {
        std::fs::write(&program, "another build")?;
        let file = std::fs::File::options().write(true).open(&program)?;
        file.set_modified(made)
    };
    put(std::time::SystemTime::now() + Duration::from_secs(3600))?;
    offer_background(home.path())?;
    assert_eq!(std::fs::read(&program)?, b"another build");

    put(UNIX_EPOCH)?;
    offer_background(home.path())?;
    assert_eq!(made(&program), built());
    let mode = std::fs::metadata(&program)?.permissions().mode();
    assert_ne!(mode & 0o100, 0, "it can be started");
    Ok(())
}

/// An older one would start workers in the conversation's own folder, whatever
/// the user approved.
#[tokio::test]
async fn no_folder_joins_a_project_while_an_older_helper_works() -> Result<()> {
    use runner_core::project::{Organize, Workspace};

    let root = tempfile::tempdir()?;
    let home = root.path().join("home");
    std::fs::create_dir(&home)?;
    let listener = UnixListener::bind(home.join(SOCKET))?;
    let older = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (read, mut write) = stream.into_split();
            let mut lines = BufReader::new(read).lines();
            let Ok(Some(line)) = lines.next_line().await else {
                continue;
            };
            let answer = match line.contains("check_workspaces") {
                true => Err(UNKNOWN),
                false => Ok(Value::Null),
            };
            let _ = write_line(&mut write, &answer).await;
        }
    });
    let http = DynHttpClient::new(SequencedHttpClient::default());
    let app = Service::attach(&home, http, || Ok(())).await?;
    let on = |name: &str| {
        let folder = root.path().join(name);
        std::fs::create_dir(&folder).unwrap();
        Workspace {
            location: folder.to_str().unwrap().into(),
            branch: String::new(),
        }
    };
    let create = Organize::Create {
        name: "Shop".into(),
        workspace: Some(on("web")),
    };
    let project = app.organize_project(&create).await?;
    let attach = Organize::Attach {
        id: project.id.clone().unwrap(),
        workspace: on("api"),
    };
    let error = app.organize_project(&attach).await.unwrap_err();
    assert!(error.to_string().contains("before the update"), "{error}");
    assert_eq!(app.projects().await?, [project.listing().unwrap()]);
    older.abort();
    Ok(())
}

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
    background.check_workspaces().await?;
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
