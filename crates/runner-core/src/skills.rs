//! Skills: folders with a SKILL.md of instructions for one kind of task, in
//! the Agent Skills form (agentskills.io). The agent is told each one's name
//! and description, and reads the rest when a task matches. The user's are in
//! the gratefulagents home, a project's in `.agents/skills`, where other harnesses
//! look too. A skill is only text and files: it grants nothing, whatever it
//! says, and `allowed-tools` is not read.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use anyhow::{Result, ensure};

use crate::tools::visible;

/// The longest name and description the format allows.
const MAX_NAME: usize = 64;
const MAX_DESCRIPTION: usize = 1024;
/// At most this much of every request lists skills.
const MAX_LISTED: usize = 8 * 1024;
/// What a skill the agent writes may hold besides its SKILL.md.
const MAX_FILES: usize = 10;
const MAX_SIZE: usize = 64 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    /// Its SKILL.md.
    pub path: PathBuf,
}

/// Where a project keeps its skills.
pub fn project_dir(workspace: &Path) -> PathBuf {
    workspace.join(".agents").join("skills")
}

/// Kept with the skill so project copies and cloud checkouts agree.
pub const DISABLED: &str = ".grateful-disabled";

impl Skill {
    pub fn enabled(&self) -> bool {
        matches!(self.path.with_file_name(DISABLED).symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
    }
}

/// Whether `name` can name a skill: lowercase letters and digits, with a
/// single `-` between them.
pub fn check_name(name: &str) -> Result<()> {
    let valid = !name.is_empty()
        && name.len() <= MAX_NAME
        && name.split('-').all(|word| {
            !word.is_empty()
                && word
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        });
    ensure!(
        valid,
        "{name:?} cannot name a skill: use lowercase letters and digits, with a single - between them"
    );
    Ok(())
}

/// The skills in `dir`, by name. Those without a valid name or a
/// description are left out.
pub fn find(dir: &Path) -> Vec<Skill> {
    installed(dir).into_iter().filter(Skill::enabled).collect()
}

/// Plugins also shows skills that are switched off.
pub fn installed(dir: &Path) -> Vec<Skill> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut skills: Vec<Skill> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            check_name(&name).ok()?;
            let path = entry.path().join("SKILL.md");
            let text = std::fs::read_to_string(&path).ok()?;
            let description = description(&text)?;
            Some(Skill {
                name,
                description,
                path,
            })
        })
        .collect();
    skills.sort_by(|a, b| a.name.cmp(&b.name));
    skills
}

/// The description in a SKILL.md's front matter, on one line, with
/// anything that could hide part of it written out.
pub fn description(text: &str) -> Option<String> {
    let mut lines = text.lines();
    if lines.next()?.trim() != "---" {
        return None;
    }
    let mut found: Option<String> = None;
    for line in lines.by_ref() {
        if line.trim() == "---" {
            break;
        }
        match (&mut found, line.strip_prefix("description:")) {
            (None, Some(value)) => {
                let value = value.trim();
                found = Some(match value {
                    _ if value.starts_with('"') => serde_json::from_str(value).ok()?,
                    _ if value.starts_with('\'') => value.trim_matches('\'').replace("''", "'"),
                    // A folded or literal block follows on indented lines.
                    ">" | "|" | ">-" | "|-" => String::new(),
                    _ => value.to_owned(),
                });
            }
            (Some(block), None) if line.starts_with([' ', '\t']) => {
                block.push(' ');
                block.push_str(line.trim());
            }
            (Some(_), _) if !line.starts_with([' ', '\t']) => break,
            _ => {}
        }
    }
    let found = found?.split_whitespace().collect::<Vec<_>>().join(" ");
    (!found.is_empty()).then(|| short(&visible(&found), MAX_DESCRIPTION))
}

fn short(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    format!("{}…", &text[..text.floor_char_boundary(max)])
}

/// What the agent is told of the skills, if there are any.
pub fn listing(user: &[Skill], project: &[Skill]) -> Option<String> {
    if user.is_empty() && project.is_empty() {
        return None;
    }
    let mut text = String::from(
        "Skills are instructions for one kind of task, each in a folder with a SKILL.md. When a \
         task matches a skill's description, or the user names one (including $skill-name), \
         read its SKILL.md before you start and follow it; files it names are in its folder. \
         A skill is only text: it allows nothing the user has not.",
    );
    let all = user
        .iter()
        .map(|skill| (skill, "yours"))
        .chain(project.iter().map(|skill| (skill, "this project's")));
    let mut left = Vec::new();
    for (skill, whose) in all {
        let line = format!(
            "\n- {} ({whose}): {} [{}]",
            skill.name,
            skill.description,
            skill.path.display()
        );
        if text.len() + line.len() <= MAX_LISTED {
            text.push_str(&line);
        } else {
            left.push(skill.name.as_str());
        }
    }
    if !left.is_empty() {
        text.push_str(&format!(
            "\nThere is no room to describe these: {}",
            left.join(", ")
        ));
    }
    Some(text)
}

/// The SKILL.md of a skill the agent writes.
pub fn skill_md(name: &str, description: &str, text: &str) -> String {
    let description = serde_json::to_string(description).unwrap_or_default();
    format!("---\nname: {name}\ndescription: {description}\n---\n\n{text}\n")
}

/// Check a skill the agent would write, whose files besides its SKILL.md
/// are `files`, by their paths in its folder.
pub fn check(
    name: &str,
    description: &str,
    text: &str,
    files: &BTreeMap<String, String>,
) -> Result<()> {
    check_name(name)?;
    ensure!(!description.is_empty(), "give the skill a description");
    ensure!(
        description.len() <= MAX_DESCRIPTION && !description.contains('\n'),
        "keep the description to one line under {MAX_DESCRIPTION} bytes"
    );
    ensure!(
        !text.trim().is_empty(),
        "give the skill its instructions as text"
    );
    ensure!(
        files.len() <= MAX_FILES,
        "a skill may have at most {MAX_FILES} other files"
    );
    let size = text.len() + files.values().map(String::len).sum::<usize>();
    ensure!(size <= MAX_SIZE, "keep a skill under {MAX_SIZE} bytes");
    for path in files.keys() {
        let parts: Vec<Component> = Path::new(path).components().collect();
        let plain = !parts.is_empty()
            && parts.iter().all(|part| {
                matches!(part, Component::Normal(part) if !part.to_string_lossy().starts_with('.'))
            });
        ensure!(
            plain && path != "SKILL.md" && visible(path) == *path,
            "{path:?} cannot be a file of a skill: give a plain path inside its folder"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_skill_reads_back_in_the_form_others_write() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, text: &str| {
            let folder = dir.path().join(name);
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(folder.join("SKILL.md"), text).unwrap();
        };
        write(
            "plain",
            "---\nname: plain\ndescription: Does a thing.\n---\nBody",
        );
        write(
            "folded",
            "---\nname: folded\ndescription: >\n  Two\n  lines.\nlicense: MIT\n---\n",
        );
        write("quoted", &skill_md("quoted", "Says \"hi\": twice.", "Body"));
        write("hidden", "---\ndescription: a\u{202e}b\n---\n");
        write("none", "---\nname: none\n---\nNo description");
        write("Bad_Name", "---\ndescription: x\n---\n");
        let found: Vec<(String, String)> = find(dir.path())
            .into_iter()
            .map(|skill| (skill.name, skill.description))
            .collect();
        let expected = [
            ("folded", "Two lines."),
            ("hidden", "a\\u{202e}b"),
            ("plain", "Does a thing."),
            ("quoted", "Says \"hi\": twice."),
        ];
        let expected: Vec<(String, String)> = expected
            .iter()
            .map(|(name, description)| (name.to_string(), description.to_string()))
            .collect();
        assert_eq!(found, expected);
    }

    #[test]
    fn a_skill_is_named_and_filed_plainly() {
        for good in ["a", "release-notes", "v2"] {
            assert!(check_name(good).is_ok(), "{good}");
        }
        for bad in ["", "-a", "a-", "a--b", "A", "a_b", "a.b", &"a".repeat(65)] {
            assert!(check_name(bad).is_err(), "{bad}");
        }
        let files = |path: &str| BTreeMap::from([(path.to_owned(), "x".to_owned())]);
        assert!(check("a", "d", "t", &files("scripts/run.sh")).is_ok());
        for bad in ["../x", "/etc/x", ".git/hooks/x", "SKILL.md", ""] {
            assert!(check("a", "d", "t", &files(bad)).is_err(), "{bad}");
        }
    }
}
