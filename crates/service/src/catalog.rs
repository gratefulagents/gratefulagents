//! The public directory used by `skills find`. Search and preview do not
//! write to disk, run an installer or use the user's GitHub credentials.

use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use aws_lc_rs::digest;
use reqwest::{Client, RequestBuilder};
use runner_core::skills;
use runner_core::tools::visible;
use serde::{Deserialize, de::DeserializeOwned};

mod install;
pub use install::{Installed, files, installed};

#[cfg(test)]
mod tests;

const DIRECTORY: &str = "https://skills.sh";
const GITHUB: &str = "https://api.github.com";
const MAX_FILES: usize = 256;
const MAX_BYTES: usize = 2 << 20;
const MAX_FILE: usize = 512 << 10;

type Files = BTreeMap<String, String>;

/// Only GitHub-backed listings. Never turn a search result, pasted URL or
/// project metadata into a request to an arbitrary host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Source(String);

impl Source {
    pub fn parse(id: &str) -> Result<Self> {
        let mut parts = id.split('/');
        let owner = parts.next().unwrap_or_default();
        let repo = parts.next().unwrap_or_default();
        let name = parts.next().unwrap_or_default();
        ensure!(
            !owner.is_empty()
                && owner.len() <= 39
                && owner
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && !matches!(repo, "" | "." | "..")
                && repo.len() <= 100
                && repo
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
                && skills::check_name(name).is_ok()
                && parts.next().is_none(),
            "Use a skills.sh link with a GitHub owner, repository and skill name."
        );
        Ok(Self(id.to_owned()))
    }

    pub fn from_url(url: &str) -> Result<Self> {
        let url = url.trim().split(['?', '#']).next().unwrap_or_default();
        let id = url
            .strip_prefix("https://skills.sh/")
            .or_else(|| url.strip_prefix("https://www.skills.sh/"))
            .context("Paste a link like https://skills.sh/anthropics/skills/frontend-design.")?;
        Self::parse(id.trim_end_matches('/'))
    }

    pub fn name(&self) -> &str {
        self.0.rsplit_once('/').unwrap().1
    }

    pub fn repo(&self) -> &str {
        self.0.rsplit_once('/').unwrap().0
    }

    pub fn url(&self) -> String {
        format!("{DIRECTORY}/{}", self.0)
    }
}

#[derive(Clone)]
pub struct Listing {
    pub source: Source,
    pub about: String,
}

pub fn featured() -> Vec<Listing> {
    [
        (
            "anthropics/skills/frontend-design",
            "Design distinctive web interfaces.",
        ),
        (
            "vercel-labs/agent-skills/vercel-react-best-practices",
            "Improve performance in React and Next.js.",
        ),
        (
            "anthropics/skills/webapp-testing",
            "Test local web apps with Playwright.",
        ),
        (
            "anthropics/skills/pdf",
            "Read, create and edit PDF documents.",
        ),
    ]
    .into_iter()
    .map(|(id, about)| Listing {
        source: Source::parse(id).unwrap(),
        about: about.into(),
    })
    .collect()
}

fn web() -> Result<Client> {
    Ok(Client::builder()
        .user_agent("Grateful desktop")
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(20))
        .build()?)
}

async fn json<T: DeserializeOwned>(request: RequestBuilder, limit: usize) -> Result<T> {
    let mut response = request.send().await?;
    if matches!(response.status().as_u16(), 403 | 429) {
        bail!("The service is limiting requests. Try again later.");
    }
    ensure!(
        response.status().is_success(),
        "The service replied with {}.",
        response.status()
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            bytes.len() + chunk.len() <= limit,
            "The download is too large."
        );
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).context("The service returned an unreadable response.")
}

pub async fn search(query: &str) -> Result<Vec<Listing>> {
    search_at(DIRECTORY, query).await
}

async fn search_at(base: &str, query: &str) -> Result<Vec<Listing>> {
    #[derive(Deserialize)]
    struct Results {
        skills: Vec<Hit>,
    }
    #[derive(Deserialize)]
    struct Hit {
        id: String,
        installs: u64,
    }
    let request = web()?
        .get(format!("{base}/api/search"))
        .query(&[("q", query), ("limit", "25")]);
    let results: Results = json(request, 256 << 10)
        .await
        .context("Could not search skills.sh.")?;
    let mut seen = HashSet::new();
    Ok(results
        .skills
        .into_iter()
        .filter(|hit| seen.insert(hit.id.clone()))
        .filter_map(|hit| {
            Some(Listing {
                source: Source::parse(&hit.id).ok()?,
                about: format!("{} installs", hit.installs),
            })
        })
        .take(25)
        .collect())
}

/// The exact bytes reviewed. The install step does not fetch anything.
pub struct Preview {
    source: Source,
    tree: String,
    files: Files,
}

impl Preview {
    pub fn source(&self) -> &Source {
        &self.source
    }
    pub fn files(&self) -> &Files {
        &self.files
    }
    pub fn version(&self) -> &str {
        &self.tree[..8]
    }
}

#[derive(Deserialize)]
struct Snapshot {
    files: Vec<SnapshotFile>,
}

#[derive(Deserialize)]
struct SnapshotFile {
    path: String,
    contents: String,
}

#[derive(Deserialize)]
struct Tree {
    sha: String,
    truncated: bool,
    tree: Vec<Entry>,
}

#[derive(Deserialize)]
struct Entry {
    path: String,
    mode: String,
    sha: String,
}

pub async fn preview(source: Source) -> Result<Preview> {
    preview_at(DIRECTORY, GITHUB, source).await
}

async fn preview_at(base: &str, github: &str, source: Source) -> Result<Preview> {
    let web = web()?;
    let request = web.get(format!("{base}/api/download/{}", source.0));
    let snapshot: Snapshot = json(request, MAX_BYTES * 3)
        .await
        .context("Could not download this skill from skills.sh.")?;
    let files = snapshot.checked(&source)?;
    let request = web.get(format!(
        "{github}/repos/{}/git/trees/HEAD?recursive=1",
        source.repo()
    ));
    let tree: Tree = json(request, 12 << 20)
        .await
        .context("Could not check this skill against GitHub.")?;
    tree.verify(&files)?;
    Ok(Preview {
        source,
        tree: tree.sha,
        files,
    })
}

fn plain(path: &str) -> bool {
    path.len() <= 512
        && !path.contains(['\\', ':'])
        && visible(path) == path
        && !path.chars().any(char::is_control)
        && path
            .split('/')
            .all(|part| !part.is_empty() && !part.starts_with('.'))
        && path.split('/').count() <= 16
}

impl Snapshot {
    fn checked(self, source: &Source) -> Result<Files> {
        ensure!(
            self.files.len() <= MAX_FILES,
            "A skill can have at most {MAX_FILES} files."
        );
        let mut files = Files::new();
        let mut names = HashSet::new();
        let mut size = 0;
        for SnapshotFile { path, contents } in self.files {
            ensure!(
                plain(&path) && names.insert(path.to_lowercase()),
                "The skill contains an unsafe or repeated file name."
            );
            size += contents.len();
            ensure!(
                contents.len() <= MAX_FILE && size <= MAX_BYTES && !contents.contains('\0'),
                "Only text skills up to 2 MB with files up to 512 KB are supported."
            );
            files.insert(path, contents);
        }
        let text = files
            .get("SKILL.md")
            .context("The download has no SKILL.md.")?;
        let mut lines = text.lines().skip(1);
        let name = lines
            .by_ref()
            .take_while(|line| line.trim() != "---")
            .find_map(|line| line.strip_prefix("name:"));
        ensure!(
            name.map(|name| name.trim().trim_matches(['\'', '"'])) == Some(source.name())
                && skills::description(text).is_some()
                && lines.any(|line| line.trim() == "---")
                && lines.any(|line| !line.trim().is_empty()),
            "SKILL.md must have the listed name, a description and instructions."
        );
        Ok(files)
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// GitHub's tree identifies blobs using Git's SHA-1 object format. A hash
/// supplied by the directory alone would not establish who wrote the files.
fn blob(text: &str) -> String {
    let mut hash = digest::Context::new(&digest::SHA1_FOR_LEGACY_USE_ONLY);
    hash.update(format!("blob {}\0", text.len()).as_bytes());
    hash.update(text.as_bytes());
    hex(hash.finish().as_ref())
}

impl Tree {
    fn verify(&self, files: &Files) -> Result<()> {
        ensure!(
            !self.truncated
                && self.sha.len() == 40
                && self.sha.bytes().all(|b| b.is_ascii_hexdigit()),
            "GitHub did not return a complete repository listing."
        );
        let md = blob(&files["SKILL.md"]);
        let changed = "The download differs from GitHub or is incomplete. Try again after skills.sh refreshes it.";
        // The directory name can differ from the skill's name.
        let prefix = self
            .tree
            .iter()
            .find_map(|entry| {
                let prefix = entry.path.strip_suffix("SKILL.md")?;
                (entry.sha == md && (prefix.is_empty() || prefix.ends_with('/'))).then_some(prefix)
            })
            .context(changed)?;
        let mut count = 0;
        for entry in &self.tree {
            let Some(path) = entry.path.strip_prefix(prefix) else {
                continue;
            };
            if entry.mode == "040000" {
                continue;
            }
            ensure!(
                matches!(&*entry.mode, "100644" | "100755"),
                "This skill contains a link or submodule."
            );
            ensure!(
                files.get(path).is_some_and(|text| blob(text) == entry.sha),
                "{changed}"
            );
            count += 1;
        }
        ensure!(count == files.len(), "{changed}");
        Ok(())
    }
}
