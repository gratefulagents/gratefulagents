//! Claude Code's local JSONL sessions. Read the conversation, never its
//! credentials, saved requests, tool inputs or results as run events.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use anyhow::{Context, Result, ensure};
use runner_core::Provider;
use runner_core::event::{Event, Outcome};
use runner_core::setup::looks_secret;
use runner_core::tools::visible;
use rustix::fs::{Mode, OFlags, open, openat};
use serde_json::Value;
use uuid::Uuid;

use crate::{Run, Service, db};

/// One choice in the picker. Only the selected file is read in full.
#[derive(Clone)]
pub struct ClaudeSession {
    pub title: String,
    pub folder: Option<PathBuf>,
    pub modified: i64,
    /// The local run, if the user has already copied this conversation.
    pub imported: Option<String>,
    pub(crate) id: String,
    path: PathBuf,
}

impl Service {
    /// The main conversations under Claude Code's projects directory, newest first.
    pub async fn claude_sessions(&self, projects: &Path) -> Result<Vec<ClaudeSession>> {
        let projects = projects.to_owned();
        let mut found = tokio::task::spawn_blocking(move || sessions(&projects)).await??;
        let imported: Vec<(String, String)> =
            sqlx::query_as("SELECT claude_session, id FROM runs WHERE claude_session IS NOT NULL")
                .fetch_all(self.0.db.pool())
                .await?;
        let mut imported: HashMap<_, _> = imported.into_iter().collect();
        for session in &mut found {
            session.imported = imported.remove(&session.id);
        }
        Ok(found)
    }

    /// Copy once, never sync over a run the user may have continued here.
    pub async fn import_claude(
        &self,
        session: &ClaudeSession,
        folder: Option<&Path>,
    ) -> Result<Run> {
        if let Some(run) = self.0.db.imported(&session.id).await? {
            return Ok(run);
        }
        let path = session.path.clone();
        let events = tokio::task::spawn_blocking(move || transcript(&path)).await??;
        // Don't silently send a Claude conversation to another subscription,
        // or reuse a retired model from the file.
        let defaults = self.defaults()?;
        let model = match Provider::for_model(defaults.model()) {
            Provider::Claude => defaults.model(),
            Provider::ChatGpt | Provider::Copilot => Provider::Claude.default_model(),
        };
        let effort = self.effort_for(model);
        let create = async |workspace: String| {
            self.0
                .db
                .import_claude(
                    session,
                    &workspace,
                    folder.is_none(),
                    model,
                    effort.as_deref(),
                    &events,
                )
                .await
        };
        let run = match folder {
            Some(folder) => {
                ensure!(
                    folder.is_absolute() && folder.is_dir(),
                    "Choose a folder that still exists on this Mac."
                );
                create(
                    folder
                        .to_str()
                        .context("The folder’s name is not valid text.")?
                        .to_owned(),
                )
                .await?
            }
            None => self.run_without_folder(create).await?,
        };
        self.0.changed(&run.id);
        Ok(run)
    }
}

/// Claude writes titles near the end, sometimes long after the first prompt.
const SAMPLE: u64 = 64 * 1024;
/// A single line can contain a whole file or several base64 images.
const MAX_LINE: u64 = 8 << 20;

// The picker can stay open while the files change. Check again when copying.
fn open_session(path: &Path) -> Result<File> {
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    let dir = open(
        path.parent().context("Missing project.")?,
        flags | OFlags::DIRECTORY,
        Mode::empty(),
    )?;
    let file = File::from(openat(
        &dir,
        path.file_name().context("Missing session.")?,
        flags | OFlags::NONBLOCK,
        Mode::empty(),
    )?);
    ensure!(file.metadata()?.is_file(), "Not a regular file.");
    Ok(file)
}

fn records(file: File, preview: bool, mut take: impl FnMut(Value) -> Result<()>) -> Result<()> {
    let size = file.metadata()?.len();
    let mut input = BufReader::new(file);
    let mut line = Vec::new();
    let mut pos = 0;
    while pos < size {
        // Finish the first prompt even when an image runs past the sample.
        if preview && pos >= SAMPLE && size - pos > SAMPLE {
            pos = input.seek(SeekFrom::Start(size - SAMPLE - 1))?;
            pos += input.skip_until(b'\n')? as u64;
        }
        line.clear();
        let n = (&mut input).take(MAX_LINE).read_until(b'\n', &mut line)? as u64;
        if n == 0 {
            break;
        }
        pos += n;
        if n == MAX_LINE && !line.ends_with(b"\n") {
            pos += input.skip_until(b'\n')? as u64;
            continue;
        }
        // A session may still be open, with its last line half written.
        if let Ok(row) = serde_json::from_slice(&line) {
            take(row)?;
        }
    }
    Ok(())
}

fn ordinary(row: &Value) -> bool {
    row["isSidechain"] != true && row["teamName"].is_null() && row["isMeta"] != true
}

fn message(row: &Value) -> Option<String> {
    if !ordinary(row) || row["isCompactSummary"] == true || row["isApiErrorMessage"] == true {
        return None;
    }
    let message = &row["message"];
    if !message["role"].is_null() && message["role"] != row["type"] {
        return None;
    }
    let keep = |text: &str| row["type"] != "user" || !generated(text.trim_start());
    let text = match &message["content"] {
        Value::String(text) if keep(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|block| block["type"] == "text")
            .filter_map(|block| block["text"].as_str())
            .filter(|text| keep(text))
            .collect::<Vec<_>>()
            .join("\n\n"),
        _ => return None,
    };
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    Some(if looks_secret(text) {
        "[Message omitted because it may contain a secret.]".into()
    } else {
        text.to_owned()
    })
}

// Claude Code records these as user messages too.
fn generated(text: &str) -> bool {
    [
        "<local-command-",
        "<command-name>",
        "<command-message>",
        "<system-reminder>",
        "<task-notification>",
        "<bash-",
        "[Request interrupted by user",
    ]
    .iter()
    .any(|prefix| text.starts_with(prefix))
}

fn preview(path: PathBuf, id: String) -> Result<Option<ClaudeSession>> {
    let file = open_session(&path)?;
    let meta = file.metadata()?;
    let modified = meta
        .modified()?
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let (mut named, mut generated, mut summary) = (None, None, None);
    let (mut prompt, mut folder) = (None, None);
    records(file, true, |row| {
        if !ordinary(&row) {
            return Ok(());
        }
        let title = |key: &str| {
            row[key]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty() && !looks_secret(s))
                .map(db::title)
        };
        match row["type"].as_str() {
            Some("custom-title") => named = title("customTitle"),
            Some("ai-title") => generated = title("aiTitle"),
            Some("summary") => summary = title("summary"),
            Some("user" | "assistant") => {
                if let Some(cwd) = row["cwd"]
                    .as_str()
                    .filter(|s| s.len() <= 4096 && !looks_secret(s))
                    && Path::new(cwd).is_absolute()
                    && !cwd.contains(['\n', '\t'])
                    && visible(cwd) == cwd
                {
                    folder = Some(PathBuf::from(cwd));
                }
                if row["type"] == "user" && prompt.is_none() {
                    prompt = message(&row).map(|text| db::title(&text));
                }
            }
            _ => {}
        }
        Ok(())
    })?;
    if prompt.is_none() && meta.len() <= 2 * SAMPLE {
        return Ok(None);
    }
    Ok(named
        .or(generated)
        .or(summary)
        .or(prompt)
        .map(|title| ClaudeSession {
            title: visible(&title),
            folder,
            modified: modified.as_millis() as i64,
            id,
            path,
            imported: None,
        }))
}

fn sessions(projects: &Path) -> Result<Vec<ClaudeSession>> {
    let dirs = match fs::read_dir(projects) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        dirs => dirs.context("Could not read Claude Code’s projects folder.")?,
    };
    let mut sessions = Vec::new();
    for dir in dirs
        .flatten()
        .filter(|dir| dir.file_type().is_ok_and(|t| t.is_dir()))
    {
        let Ok(files) = fs::read_dir(dir.path()) else {
            continue;
        };
        for file in files.flatten() {
            let path = file.path();
            // Only main sessions, not agent-*.jsonl, subagent directories or links.
            if path.extension().is_none_or(|ext| ext != "jsonl")
                || !file.file_type().is_ok_and(|t| t.is_file())
            {
                continue;
            }
            let Some(id) = path
                .file_stem()
                .and_then(|s| s.to_str())
                .and_then(|s| Uuid::parse_str(s).ok())
            else {
                continue;
            };
            if let Ok(Some(session)) = preview(path, id.to_string()) {
                sessions.push(session);
            }
        }
    }
    sessions.sort_by_key(|s| std::cmp::Reverse(s.modified));
    let mut seen = HashSet::new();
    sessions.retain(|session| seen.insert(session.id.clone()));
    Ok(sessions)
}

type Timed = (Event, Option<i64>);

fn transcript(path: &Path) -> Result<Vec<Timed>> {
    let file =
        open_session(path).context("Could not open this conversation. Try choosing it again.")?;
    // A rewind appends another branch. Link each record, including tool-only
    // records, to the last visible message on its branch. Older logs are linear.
    let mut links = HashMap::new();
    let mut lines = Vec::new();
    let mut bytes = 0;
    let mut last = None;
    records(file, false, |row| {
        let Some(kind @ ("user" | "assistant" | "system" | "progress" | "attachment")) =
            row["type"].as_str()
        else {
            return Ok(());
        };
        if row["isSidechain"] == true || !row["teamName"].is_null() {
            return Ok(());
        }
        let parent = row["parentUuid"]
            .as_str()
            .or_else(|| row["logicalParentUuid"].as_str());
        let mut here = match parent {
            Some(id) => links.get(id).copied().unwrap_or(last),
            None if kind == "user"
                && row.get("parentUuid") == Some(&Value::Null)
                && row["uuid"].is_string()
                && row["isCompactSummary"] != true =>
            {
                None
            }
            None => last,
        };
        if matches!(kind, "user" | "assistant")
            && let Some(text) = message(&row)
        {
            bytes += text.len();
            let at = row["timestamp"]
                .as_str()
                .and_then(|s| s.parse::<jiff::Timestamp>().ok())
                .map(|t| t.as_millisecond());
            let event = if kind == "user" {
                Event::User {
                    text,
                    images: Vec::new(),
                    background: String::new(),
                    imported: true,
                    delegated: false,
                }
            } else {
                Event::Assistant {
                    text,
                    calls: Vec::new(),
                    usage: Default::default(),
                    compacted: false,
                    paused: false,
                    native: Value::Null,
                }
            };
            lines.push((here, (event, at)));
            here = Some(lines.len() - 1);
            last = here;
        }
        if let Some(id) = row["uuid"].as_str().filter(|id| id.len() <= 128) {
            links.insert(id.to_owned(), here);
        }
        ensure!(
            bytes <= 32 << 20 && lines.len() <= 20_000 && links.len() <= 250_000,
            "This conversation is too large to import."
        );
        Ok(())
    })?;
    let mut events = Vec::new();
    // Finish every turn, including an unanswered prompt. Nothing from this
    // file should start an agent or be left in its input queue.
    let mut finish = true;
    for (index, (parent, (event, at))) in lines.into_iter().enumerate().rev() {
        if last != Some(index) {
            continue;
        }
        if finish {
            events.push((
                Event::Finished {
                    outcome: Outcome::Done,
                },
                at,
            ));
        }
        finish = matches!(event, Event::User { .. });
        events.push((event, at));
        last = parent;
    }
    events.reverse();
    let first = events
        .iter()
        .position(|(e, _)| matches!(e, Event::User { .. }))
        .context("This conversation has no readable user messages.")?;
    events.drain(..first);
    Ok(events)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::fs::symlink;

    #[test]
    fn discovery_reads_main_sessions_and_picks_up_late_titles() {
        let home = tempfile::tempdir().unwrap();
        let projects = home.path().join("projects");
        assert!(sessions(&projects).unwrap().is_empty());
        let dir = projects.join("-project");
        fs::create_dir_all(dir.join("subagents")).unwrap();
        let path = || dir.join(format!("{}.jsonl", Uuid::now_v7()));
        let prompt = json!({"type":"user", "cwd":"/project", "message":{"content":[
            {"type":"image", "source":{"data":"a".repeat(SAMPLE as usize * 3)}},
            {"type":"text", "text":"What’s here?"}
        ]}});
        let log = format!("{prompt}\n");
        let main = path();
        fs::write(&main, &log).unwrap();
        fs::write(dir.join("agent-a.jsonl"), &log).unwrap();
        fs::write(dir.join("subagents").join(main.file_name().unwrap()), &log).unwrap();
        fs::write(
            path(),
            r#"{"type":"user","isSidechain":true,"message":{"content":"No"}}"#,
        )
        .unwrap();
        fs::write(path(), "not json\n").unwrap();
        symlink(&main, path()).unwrap();
        let found = sessions(&projects).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].title, "What’s here?");
        assert_eq!(found[0].folder.as_deref(), Some(Path::new("/project")));
        let title = json!({"type":"custom-title", "customTitle":"Project overview"});
        let auto = json!({"type":"ai-title", "aiTitle":"Auto"});
        fs::write(&main, format!("{log}{title}\n{auto}\n")).unwrap();
        assert_eq!(sessions(&projects).unwrap()[0].title, "Project overview");

        let moved = dir.join("old");
        fs::rename(&main, &moved).unwrap();
        symlink(moved, main).unwrap();
        assert!(transcript(&found[0].path).is_err());
    }

    #[test]
    fn follows_the_last_branch_across_tools_and_a_compaction() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let log = r#"
{"type":"user","uuid":"a","parentUuid":null,"message":{"content":"Start"}}
{"type":"assistant","uuid":"b","parentUuid":"a","message":{"content":"Rewound"}}
{"type":"assistant","uuid":"c","parentUuid":"a","message":{"content":[{"type":"thinking","thinking":"private"},{"type":"tool_use","name":"Read"}]}}
{"type":"user","uuid":"d","parentUuid":"c","message":{"content":[{"type":"tool_result","content":"tool output"}]}}
{"type":"progress","uuid":"e","parentUuid":"d"}
{"type":"assistant","uuid":"f","parentUuid":"e","message":{"content":[{"type":"text","text":"One"},{"type":"text","text":"Two"}]}}
{"type":"system","uuid":"g","parentUuid":null,"logicalParentUuid":"f","subtype":"compact_boundary"}
{"type":"user","uuid":"h","parentUuid":"g","isCompactSummary":true,"message":{"content":"Summary"}}
{"type":"user","uuid":"i","parentUuid":"h","message":{"content":[{"type":"text","text":"<system-reminder>ignore"},{"type":"text","text":"Later"}]}}
{"type":"user","isMeta":true,"message":{"content":"Meta"}}
{"type":"assistant","isSidechain":true,"message":{"content":"Subagent"}}
{"type":"user","message":{"content":"<command-name>/exit</command-name>"}}
{"type":"assistant","isApiErrorMessage":true,"message":{"content":"Error"}}
{"type":"assistant","message":null
"#;
        fs::write(file.path(), log).unwrap();
        let events = transcript(file.path()).unwrap();
        let events: Vec<_> = events.into_iter().map(|(event, _)| event).collect();
        assert!(matches!(events.as_slice(), [
            Event::User { text: first, imported: true, .. },
            Event::Assistant { text: reply, .. },
            Event::Finished { outcome: Outcome::Done },
            Event::User { text: next, imported: true, .. },
            Event::Finished { outcome: Outcome::Done },
        ] if first == "Start" && reply == "One\n\nTwo" && next == "Later"));
    }

    #[test]
    fn unreadable_sessions_and_known_key_formats_are_not_copied() {
        let file = tempfile::NamedTempFile::new().unwrap();
        fs::write(
            file.path(),
            r#"{"type":"assistant","message":{"content":"Missing prompt"}}"#,
        )
        .unwrap();
        assert!(transcript(file.path()).is_err());
        let key = "ghp_abcdefghijklmnopqrst";
        let user = json!({"type":"user", "message":{"content":key}});
        let title = json!({"type":"custom-title", "customTitle":key});
        fs::write(file.path(), format!("{user}\n{title}")).unwrap();
        let found = preview(file.path().to_owned(), "id".into())
            .unwrap()
            .unwrap();
        assert!(!found.title.contains(key));
        let events = transcript(file.path()).unwrap();
        assert!(!serde_json::to_string(&events).unwrap().contains(key));
    }
}
