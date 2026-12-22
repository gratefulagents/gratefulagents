//! A run's files, packed to move between the user's Mac and the cloud: the
//! commits the other side may not have, and a commit on the last of them of
//! all its files as they are, with what is not committed. Git leaves out
//! what it ignores, such as installed packages and builds. Files that may
//! hold secrets stay behind, and so does any file too big to move.
//!
//! Each side runs Git its own way, so both give a way to start it.

use std::path::Path;
use std::process::Stdio;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt as _;
use tokio::process::Command;

use crate::tools::visible;

/// The most a pack may hold, packed.
pub const MAX_PACK: usize = 24 << 20;
/// The largest file that moves.
const MAX_FILE: u64 = 10 << 20;

/// What moves of a run's files.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pack {
    /// The commit the run's files are on.
    pub head: String,
    /// A commit, on `head`, of all its files as they are.
    pub files: String,
    /// Where the run started, for the view of what it changed.
    pub start: String,
    /// A commit the other side has, after which come the pack's own.
    pub base: String,
    /// The branch `base` is on, there.
    pub branch: String,
    /// The objects the other side may lack: a Git pack, in base64.
    pub objects: String,
    /// What stayed behind, and why.
    pub left: Vec<String>,
}

impl std::fmt::Debug for Pack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pack")
            .field("head", &self.head)
            .field("files", &self.files)
            .field("start", &self.start)
            .field("base", &self.base)
            .field("branch", &self.branch)
            .field("objects", &self.objects.len())
            .field("left", &self.left)
            .finish()
    }
}

/// Git, started in the repository, the way its side does.
pub type Git<'a> = &'a (dyn Fn() -> Command + Send + Sync);

/// Whether `name` is a whole object id, as Git writes them, and nothing Git
/// would read another way.
pub fn object_id(name: &str) -> bool {
    matches!(name.len(), 40 | 64) && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

impl Pack {
    /// The pack, if all it names are whole object ids.
    pub fn checked(&self) -> Result<&Self, String> {
        let names = [&self.head, &self.files, &self.start, &self.base];
        match names.iter().all(|name| object_id(name)) {
            true => Ok(self),
            false => Err("The packed files name a commit wrongly.".to_owned()),
        }
    }
}

/// Git that takes each path it is given as it is, with no pattern in it.
fn literal(git: Git<'_>) -> Command {
    let mut git = git();
    git.env("GIT_LITERAL_PATHSPECS", "1");
    git
}

/// A folder of its own for each pack made, gone when this is.
fn scratch() -> Result<Gone, String> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static MADE: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    let made = MADE.fetch_add(1, Ordering::Relaxed);
    let name = format!("gratefulagents-pack-{}-{made}-{nanos}", std::process::id());
    let folder = std::env::temp_dir().join(name);
    // Never one that is there already, which may be another's.
    std::fs::create_dir(&folder).map_err(|error| error.to_string())?;
    Ok(Gone(folder))
}

/// Whether the file at `path` may hold secrets, going by its name, as Claude
/// Code's move to the cloud leaves them out too.
pub fn secret_like(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    let examples = [".example", ".sample", ".template", ".dist"];
    if name == ".env" || (name.starts_with(".env.") && !examples.iter().any(|e| name.ends_with(e)))
    {
        return true;
    }
    // Keep token files and in-progress replacements on this machine.
    if name.ends_with("-token.json") || name.contains("-token.json.tmp-") {
        return true;
    }
    let named = [
        ".npmrc",
        ".pypirc",
        ".netrc",
        ".git-credentials",
        ".dockercfg",
        "kubeconfig",
        "credentials",
        "credentials.json",
        "secrets.json",
        "secrets.yaml",
        "secrets.yml",
        "service-account.json",
    ];
    let keys = ["id_rsa", "id_dsa", "id_ecdsa", "id_ed25519"];
    let ends = [
        ".pem",
        ".key",
        ".p12",
        ".pfx",
        ".jks",
        ".keystore",
        ".tfvars",
        ".tfstate",
        ".tfstate.backup",
        ".kubeconfig",
    ];
    named.contains(&name.as_str())
        || keys.iter().any(|key| name.starts_with(key))
        || ends.iter().any(|end| name.ends_with(end))
}

/// Pack the files of the repository `git` works in, for a side that has
/// `base` on its `branch`. `start` is where the run started.
pub async fn pack(
    git: Git<'_>,
    dir: &Path,
    base: &str,
    branch: &str,
    start: &str,
) -> Result<Pack, String> {
    let git: &(dyn Fn() -> Command + Send + Sync) = &|| literal(git);
    let head = text(git().args(["rev-parse", "--verify", "HEAD^{commit}"])).await?;
    let base = text(git().args(["rev-parse", "--verify", &format!("{base}^{{commit}}")])).await?;
    unpushed_secrets(git, &base).await?;
    // An index of our own, so the user's stays as it is.
    let scratch = scratch()?;
    let index = scratch.0.join("index");
    let scratched = || {
        let mut git = git();
        git.env("GIT_INDEX_FILE", &index);
        git
    };
    text(scratched().args(["read-tree", "HEAD"])).await?;
    text(scratched().args(["add", "-A", "--", "."])).await?;
    let changed = text(scratched().args([
        "diff",
        "--cached",
        "--name-only",
        "--no-renames",
        "--diff-filter=AM",
        "-z",
        "HEAD",
    ]))
    .await?;
    let mut left = Vec::new();
    let mut back = Vec::new();
    for path in changed.split('\0').filter(|path| !path.is_empty()) {
        let size = std::fs::symlink_metadata(dir.join(path))
            .map(|meta| meta.len())
            .ok();
        if secret_like(path) {
            left.push(format!("{} (it may hold secrets)", visible(path)));
            back.push(path.to_owned());
        } else if let Some(size) = size.filter(|size| *size > MAX_FILE) {
            left.push(format!(
                "{} ({} MB, too big to move)",
                visible(path),
                size >> 20
            ));
            back.push(path.to_owned());
        }
    }
    if !back.is_empty() {
        let mut reset = scratched();
        reset.args(["reset", "-q", "HEAD", "--"]).args(&back);
        text(&mut reset).await?;
    }
    let tree = text(scratched().arg("write-tree")).await?;
    let mut commit = git();
    commit
        .args(["commit-tree", &tree, "-p", &head, "-m"])
        .arg("What was not committed when the run moved")
        .envs([
            ("GIT_AUTHOR_NAME", "gratefulagents"),
            ("GIT_AUTHOR_EMAIL", "gratefulagents@localhost"),
            ("GIT_COMMITTER_NAME", "gratefulagents"),
            ("GIT_COMMITTER_EMAIL", "gratefulagents@localhost"),
        ]);
    let files = text(&mut commit).await?;
    let mut objects = git();
    objects.args([
        "pack-objects",
        "--revs",
        "--stdout",
        "-q",
        "--missing=allow-promisor",
    ]);
    let bytes = piped(&mut objects, format!("{files}\n^{base}\n").as_bytes()).await?;
    if bytes.len() > MAX_PACK {
        return Err(format!(
            "The run's files come to {} MB packed, more than the {} MB a move takes. Commit and \
             push the large ones first, or have Git ignore them.",
            bytes.len() >> 20,
            MAX_PACK >> 20
        ));
    }
    Ok(Pack {
        head,
        files,
        start: start.to_owned(),
        base,
        branch: branch.to_owned(),
        objects: STANDARD.encode(bytes),
        left,
    })
}

/// Refuse to move commits after `base` that add or change a file that may
/// hold secrets, which would leave with them: the user is to say so first.
/// Of a merge only what neither side had counts, as the rest is in commits
/// of its own, here or on GitHub.
async fn unpushed_secrets(git: Git<'_>, base: &str) -> Result<(), String> {
    let commits = text(git().args(["rev-list", &format!("{base}..HEAD")])).await?;
    for commit in commits.lines().filter(|commit| !commit.is_empty()) {
        let paths = text(git().args([
            "diff-tree",
            "-r",
            "-c",
            "--no-commit-id",
            "--name-only",
            "--no-renames",
            "--diff-filter=AM",
            "-z",
            commit,
        ]))
        .await?;
        if let Some(path) = paths.split('\0').find(|path| secret_like(path)) {
            let subject = text(git().args(["log", "-1", "--format=%s", commit])).await?;
            return Err(format!(
                "{} may hold secrets, and the commit {} “{}”, which is not on GitHub, has it. \
                 Take it out of that commit, or push the commit yourself if it is meant to be \
                 there, then move the run again.",
                visible(path),
                &commit[..8.min(commit.len())],
                visible(&subject),
            ));
        }
    }
    Ok(())
}

/// Take the objects of `pack` into the repository `git` works in, which has
/// its base. Nothing is checked out.
pub async fn take_in(git: Git<'_>, pack: &Pack) -> Result<(), String> {
    pack.checked()?;
    let bytes = STANDARD
        .decode(&pack.objects)
        .map_err(|_| "The packed files are not whole.".to_owned())?;
    piped(git().args(["index-pack", "--stdin"]), &bytes).await?;
    for (name, kind) in [(&pack.head, "commit"), (&pack.files, "commit")] {
        text(git().args(["cat-file", "-e", &format!("{name}^{{{kind}}}")]))
            .await
            .map_err(|_| "The packed files lack a commit they need.".to_owned())?;
    }
    Ok(())
}

/// Whether the repository `git` works in has the commit `name`, a whole
/// object id.
pub async fn has(git: Git<'_>, name: &str) -> bool {
    if !object_id(name) {
        return false;
    }
    text(git().args(["cat-file", "-e", &format!("{name}^{{commit}}")]))
        .await
        .is_ok()
}

/// Removes the folder as it goes.
struct Gone(std::path::PathBuf);

impl Drop for Gone {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn text(git: &mut Command) -> Result<String, String> {
    let output = git
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|error| format!("Git could not run: {error}"))?;
    said(&output)?;
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

async fn piped(git: &mut Command, input: &[u8]) -> Result<Vec<u8>, String> {
    let mut child = git
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| format!("Git could not run: {error}"))?;
    let mut stdin = child.stdin.take().expect("it is piped");
    let input = input.to_vec();
    let writing = tokio::spawn(async move {
        let _ = stdin.write_all(&input).await;
    });
    let output = child
        .wait_with_output()
        .await
        .map_err(|error| format!("Git could not run: {error}"))?;
    let _ = writing.await;
    said(&output)?;
    Ok(output.stdout)
}

fn said(output: &std::process::Output) -> Result<(), String> {
    if output.status.success() {
        return Ok(());
    }
    let said = String::from_utf8_lossy(&output.stderr);
    let line = said.lines().rev().find(|line| !line.trim().is_empty());
    Err(format!(
        "Git failed: {}",
        visible(line.unwrap_or("it gave no reason"))
    ))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    fn git_in(dir: &Path) -> impl Fn() -> Command + Send + Sync + use<> {
        let dir = dir.to_owned();
        move || {
            let mut git = Command::new("git");
            git.current_dir(&dir)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_AUTHOR_NAME", "T")
                .env("GIT_AUTHOR_EMAIL", "t@example.com")
                .env("GIT_COMMITTER_NAME", "T")
                .env("GIT_COMMITTER_EMAIL", "t@example.com");
            git
        }
    }

    async fn run(git: &(dyn Fn() -> Command + Send + Sync), args: &[&str]) -> String {
        text(git().args(args)).await.unwrap()
    }

    #[test]
    fn files_that_may_hold_secrets_are_known_by_name() {
        for name in [
            ".env",
            "app/.env.local",
            "data/cloud-token.json",
            "github-token.json.tmp-123-4",
            "slack-123-token.json",
            "id_ed25519",
            "deploy/key.pem",
            "prod.tfvars",
            ".npmrc",
        ] {
            assert!(secret_like(name), "{name}");
        }
        for name in [
            ".env.example",
            "src/env.rs",
            "keys.md",
            "README.md",
            "monkey.txt",
        ] {
            assert!(!secret_like(name), "{name}");
        }
    }

    #[tokio::test]
    async fn a_runs_files_move_with_what_was_not_committed() {
        let dir = tempfile::tempdir().unwrap();
        let (here, there) = (dir.path().join("here"), dir.path().join("there"));
        std::fs::create_dir_all(&here).unwrap();
        let mine = git_in(&here);
        run(&mine, &["init", "-q", "-b", "main"]).await;
        std::fs::write(here.join("a.txt"), "one\n").unwrap();
        std::fs::write(here.join(".gitignore"), "target/\n").unwrap();
        run(&mine, &["add", "."]).await;
        run(&mine, &["commit", "-qm", "first"]).await;
        let base = run(&mine, &["rev-parse", "HEAD"]).await;
        run(
            &git_in(dir.path()),
            &[
                "clone",
                "-q",
                here.to_str().unwrap(),
                there.to_str().unwrap(),
            ],
        )
        .await;
        // A commit, a change not committed, a new file, one Git ignores,
        // one that may hold secrets and one too big.
        std::fs::write(here.join("a.txt"), "two\n").unwrap();
        run(&mine, &["commit", "-qam", "second"]).await;
        std::fs::write(here.join("a.txt"), "three\n").unwrap();
        std::fs::write(here.join("new.txt"), "new\n").unwrap();
        std::fs::create_dir_all(here.join("target")).unwrap();
        std::fs::write(here.join("target/built"), "built\n").unwrap();
        std::fs::write(here.join(".env"), "KEY=secret-6c1d\n").unwrap();
        std::fs::write(here.join("big.bin"), vec![7u8; (MAX_FILE + 1) as usize]).unwrap();

        let pack = pack(&mine, &here, &base, "main", &base).await.unwrap();
        assert_eq!(pack.left.len(), 2, "{:?}", pack.left);
        assert!(pack.left[0].starts_with(".env") || pack.left[1].starts_with(".env"));
        // The user's own index is as it was.
        assert_eq!(run(&mine, &["diff", "--cached", "--name-only"]).await, "");

        let theirs = git_in(&there);
        assert!(!has(&theirs, &pack.head).await);
        take_in(&theirs, &pack).await.unwrap();
        run(&theirs, &["reset", "-q", "--hard", &pack.files]).await;
        run(&theirs, &["reset", "-q", &pack.head]).await;
        let read = |name: &str| std::fs::read_to_string(there.join(name)).ok();
        assert_eq!(read("a.txt").as_deref(), Some("three\n"));
        assert_eq!(read("new.txt").as_deref(), Some("new\n"));
        assert_eq!(
            (read(".env"), read("target/built"), read("big.bin")),
            (None, None, None)
        );
        assert_eq!(run(&theirs, &["log", "-1", "--format=%s"]).await, "second");
        let status = run(&theirs, &["status", "--porcelain"]).await;
        assert_eq!(status, "M a.txt\n?? new.txt", "{status}");
    }

    /// A repository at `dir` with one commit, and its id.
    async fn committed(dir: &Path) -> String {
        std::fs::create_dir_all(dir).unwrap();
        let git = git_in(dir);
        run(&git, &["init", "-q", "-b", "main"]).await;
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        run(&git, &["add", "."]).await;
        run(&git, &["commit", "-qm", "first"]).await;
        run(&git, &["rev-parse", "HEAD"]).await
    }

    /// What `pack` has of the file `name`.
    async fn has_file(git: &(dyn Fn() -> Command + Send + Sync), pack: &Pack, name: &str) -> bool {
        let tree = format!("{}^{{tree}}", pack.files);
        run(git, &["ls-tree", "-r", "--name-only", &tree])
            .await
            .lines()
            .any(|line| line == name)
    }

    #[tokio::test]
    async fn packs_made_at_once_keep_to_their_own_files() {
        let dir = tempfile::tempdir().unwrap();
        let (one, two) = (dir.path().join("one"), dir.path().join("two"));
        let base = committed(&one).await;
        run(
            &git_in(dir.path()),
            &["clone", "-q", one.to_str().unwrap(), two.to_str().unwrap()],
        )
        .await;
        // Where packs of this commit were made before, which is another's.
        let old = std::env::temp_dir().join(format!(
            "gratefulagents-pack-{}-{}",
            std::process::id(),
            &base[..12]
        ));
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("theirs"), "").unwrap();
        std::fs::write(one.join("only-one.txt"), "1\n").unwrap();
        std::fs::write(two.join("only-two.txt"), "2\n").unwrap();
        let (git_one, git_two) = (git_in(&one), git_in(&two));
        let (first, second) = tokio::join!(
            pack(&git_one, &one, &base, "main", &base),
            pack(&git_two, &two, &base, "main", &base),
        );
        let (first, second) = (first.unwrap(), second.unwrap());
        assert!(has_file(&git_one, &first, "only-one.txt").await);
        assert!(!has_file(&git_one, &first, "only-two.txt").await);
        assert!(has_file(&git_two, &second, "only-two.txt").await);
        assert!(!has_file(&git_two, &second, "only-one.txt").await);
        assert!(old.join("theirs").exists(), "another's folder was removed");
        let _ = std::fs::remove_dir_all(&old);
    }

    #[tokio::test]
    async fn a_file_is_known_by_its_name_whatever_it_looks_like() {
        let dir = tempfile::tempdir().unwrap();
        let here = dir.path().join("here");
        let base = committed(&here).await;
        // Git would read these names as patterns and magic.
        for name in [":key.pem", "id_rsa[1]", "*.tfvars"] {
            std::fs::write(here.join(name), "secret-6c1d\n").unwrap();
        }
        let mine = git_in(&here);
        let pack = pack(&mine, &here, &base, "main", &base).await.unwrap();
        for name in [":key.pem", "id_rsa[1]", "*.tfvars"] {
            assert!(!has_file(&mine, &pack, name).await, "{name} moved");
        }
        assert_eq!(pack.left.len(), 3, "{:?}", pack.left);
    }

    #[tokio::test]
    async fn a_commit_not_pushed_with_a_secret_in_it_does_not_move() {
        let dir = tempfile::tempdir().unwrap();
        let here = dir.path().join("here");
        let base = committed(&here).await;
        let mine = git_in(&here);
        std::fs::write(here.join(".env"), "KEY=secret-6c1d\n").unwrap();
        run(&mine, &["add", "-f", ".env"]).await;
        run(&mine, &["commit", "-qm", "keys"]).await;
        // Taken out again later, it is still in that commit.
        run(&mine, &["rm", "-q", "--cached", ".env"]).await;
        run(&mine, &["commit", "-qm", "no keys"]).await;
        let refused = pack(&mine, &here, &base, "main", &base).await.unwrap_err();
        assert!(
            refused.contains(".env") && refused.contains("“keys”"),
            "{refused}"
        );
        assert!(refused.contains("push the commit yourself"), "{refused}");
    }

    #[tokio::test]
    async fn a_merge_moves_unless_it_adds_a_secret_itself() {
        let dir = tempfile::tempdir().unwrap();
        let here = dir.path().join("here");
        committed(&here).await;
        let mine = git_in(&here);
        run(&mine, &["switch", "-qc", "work"]).await;
        std::fs::write(here.join("work.txt"), "work\n").unwrap();
        run(&mine, &["add", "."]).await;
        run(&mine, &["commit", "-qm", "work"]).await;
        // A key for tests that is on the other side's branch already.
        run(&mine, &["switch", "-q", "main"]).await;
        std::fs::write(here.join("fixture.pem"), "for tests\n").unwrap();
        run(&mine, &["add", "."]).await;
        run(&mine, &["commit", "-qm", "fixture"]).await;
        let base = run(&mine, &["rev-parse", "HEAD"]).await;
        run(&mine, &["switch", "-q", "work"]).await;
        run(&mine, &["merge", "-q", "--no-edit", "main"]).await;
        pack(&mine, &here, &base, "main", &base).await.unwrap();

        std::fs::write(here.join("extra.key"), "secret-6c1d\n").unwrap();
        run(&mine, &["add", "."]).await;
        run(&mine, &["commit", "-q", "--amend", "--no-edit"]).await;
        let refused = pack(&mine, &here, &base, "main", &base).await.unwrap_err();
        assert!(refused.contains("extra.key"), "{refused}");
    }

    #[tokio::test]
    async fn a_pack_that_names_no_commit_never_reaches_git() {
        let never = || -> Command { panic!("Git was started") };
        let whole = "a".repeat(40);
        for wrong in [
            "HEAD",
            "--upload-pack=touch /tmp/x",
            &"A".repeat(40),
            &"a".repeat(39),
        ] {
            let pack = Pack {
                head: wrong.to_owned(),
                files: whole.clone(),
                start: whole.clone(),
                base: whole.clone(),
                branch: "main".into(),
                objects: String::new(),
                left: Vec::new(),
            };
            assert!(take_in(&never, &pack).await.is_err(), "{wrong}");
            assert!(!has(&never, wrong).await, "{wrong}");
        }
        assert!(object_id(&"0".repeat(64)));
    }
}
