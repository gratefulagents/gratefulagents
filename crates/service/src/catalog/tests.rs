use std::fs;

use axum::Router;
use axum::routing::get;
use rig_core::http_client::DynHttpClient;
use rig_core::test_utils::SequencedHttpClient;
use serde_json::json;
use tempfile::tempdir;

use super::*;
use crate::Service;

const ID: &str = "example/tools/tidy";
const MD: &str = "---\nname: tidy\ndescription: Organize files.\n---\nRead notes/guide.md.";

fn example() -> Preview {
    Preview {
        source: Source::parse(ID).unwrap(),
        tree: "d".repeat(40),
        files: Files::from([
            ("SKILL.md".into(), MD.into()),
            ("notes/guide.md".into(), "Hello".into()),
        ]),
    }
}

#[test]
fn links_are_identifiers_not_download_addresses() {
    assert_eq!(
        Source::from_url("https://www.skills.sh/example/tools/tidy/?ref=foo").unwrap(),
        example().source
    );
    for url in [
        "https://skills.sh@evil.org/example/tools/tidy",
        "https://skills.sh/../tools/tidy",
        "http://skills.sh/example/tools/tidy",
        "https://skills.sh/example/tools/%2e%2e",
        "https://skills.sh/example/tools/tidy/file",
    ] {
        assert!(Source::from_url(url).is_err(), "{url}");
    }
}

#[test]
fn unsafe_or_incomplete_downloads_never_reach_preview() {
    let source = example().source;
    for path in [
        "../other",
        "SKILL.md",
        "skill.MD",
        "/x",
        "a//b",
        ".git/config",
        ".grateful-source.json",
        "a\\..\\x",
        "x\u{202e}foo",
        "test\nx",
    ] {
        let snapshot = Snapshot {
            files: vec![
                SnapshotFile {
                    path: "SKILL.md".into(),
                    contents: MD.into(),
                },
                SnapshotFile {
                    path: path.into(),
                    contents: "text".into(),
                },
            ],
        };
        assert!(snapshot.checked(&source).is_err(), "{path}");
    }
    for text in [
        MD.replace("tidy", "other"),
        MD.replace("description:", "about:"),
        "---\nname: tidy\ndescription: None".into(),
        "x".repeat(MAX_FILE + 1),
    ] {
        let snapshot = Snapshot {
            files: vec![SnapshotFile {
                path: "SKILL.md".into(),
                contents: text,
            }],
        };
        assert!(snapshot.checked(&source).is_err());
    }
    let mut tree = Tree {
        sha: "a".repeat(40),
        truncated: false,
        tree: vec![
            Entry {
                path: "alias/SKILL.md".into(),
                mode: "100644".into(),
                sha: blob(MD),
            },
            Entry {
                path: "alias/notes/guide.md".into(),
                mode: "120000".into(),
                sha: blob("Hello"),
            },
        ],
    };
    assert!(tree.verify(&example().files).is_err());
    tree.tree[1].mode = "100644".into();
    tree.verify(&example().files).unwrap();
    tree.tree[1].sha = blob("changed");
    assert!(tree.verify(&example().files).is_err());
    tree.tree.pop();
    assert!(tree.verify(&example().files).is_err());
}

#[tokio::test]
async fn search_and_review_use_the_cli_protocol_and_an_independent_git_tree() {
    let app = Router::new()
        .route("/api/search", get(|uri: axum::http::Uri| async move {
            assert_eq!(uri.query().unwrap(), "q=a+%26+b&limit=25");
            json!({"skills":[{"id":ID,"installs":87},{"id":"example.com/tidy","installs":700}]}).to_string()
        }))
        .route("/api/download/example/tools/tidy", get(|| async {
            json!({"files":[{"path":"SKILL.md","contents":MD}]}).to_string()
        }))
        .route("/repos/example/tools/git/trees/HEAD", get(|| async {
            json!({"tree":[{"path":"skills/other/SKILL.md","mode":"100644","sha":blob(MD)}],"sha":"a".repeat(40),"truncated":false}).to_string()
        }));
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", socket.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
    let results = search_at(&base, "a & b").await.unwrap();
    assert_eq!(results.len(), 1);
    let preview = preview_at(&base, &base, results[0].source.clone())
        .await
        .unwrap();
    assert_eq!(preview.files["SKILL.md"], MD);
    server.abort();
}

#[tokio::test]
async fn installs_are_scoped_and_updates_preserve_the_switch_and_local_changes() {
    let home = tempdir().unwrap();
    let project = tempdir().unwrap();
    let service = Service::open(
        home.path(),
        DynHttpClient::new(SequencedHttpClient::default()),
    )
    .await
    .unwrap();
    let mut preview = example();
    for i in 0..76 {
        preview.files.insert(format!("rules/{i}.md"), "rule".into());
    }
    service.install_skill(None, &preview, None).unwrap();
    assert!(service.install_skill(None, &preview, None).is_err());
    let user = service.skills_dir();
    assert_eq!(files(&user.join("tidy")).unwrap(), preview.files);
    assert_eq!(service.skills()[0].description, "Organize files.");
    let old = installed(&user).pop().unwrap();
    service.switch_skill(None, &old, false).unwrap();
    assert!(service.skills().is_empty());
    let off = installed(&user).pop().unwrap();
    assert!(!off.enabled);
    preview.files.remove("notes/guide.md");
    service.install_skill(None, &preview, Some(&off)).unwrap();
    assert!(!user.join("tidy/notes/guide.md").exists());
    assert!(service.skills().is_empty());
    let updated = installed(&user).pop().unwrap();
    service.switch_skill(None, &updated, true).unwrap();
    let updated = installed(&user).pop().unwrap();
    fs::write(user.join("tidy/new"), "my notes").unwrap();
    assert!(
        service
            .install_skill(None, &preview, Some(&updated))
            .is_err()
    );
    assert_eq!(
        fs::read_to_string(user.join("tidy/new")).unwrap(),
        "my notes"
    );
    let scope = Some(project.path());
    let dir = skills::project_dir(project.path());
    std::os::unix::fs::symlink(home.path(), project.path().join(".agents")).unwrap();
    assert!(service.install_skill(scope, &preview, None).is_err());
    assert!(
        service
            .switch_skill(scope, &installed(&dir)[0], false)
            .is_err()
    );
    fs::remove_file(project.path().join(".agents")).unwrap();
    service.install_skill(scope, &preview, None).unwrap();
    let old = installed(&dir).pop().unwrap();
    service.remove_download(project.path(), &old).unwrap();
    assert!(skills::find(&dir).is_empty());
    assert_eq!(service.skills().len(), 1);
}
