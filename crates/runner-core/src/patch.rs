//! Edits in the patch format OpenAI's models are trained to write.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use anyhow::{Context, Result, bail, ensure};

pub const DESCRIPTION: &str = "Create, edit, move or delete files. Either the whole patch applies or none of it does. Format:

*** Begin Patch
*** Update File: src/a.rs
@@ fn name_of_enclosing_function
 unchanged line
-line to remove
+line to add
 unchanged line
*** Update File: old/path.rs
*** Move to: new/path.rs
*** Add File: src/b.rs
+every line of a new file starts with a plus
*** Delete File: src/c.rs
*** End Patch

Start each separate edit in a file with @@, in the order they appear in the file. Include about three unchanged lines around each edit, and name the enclosing function after @@ if those lines could match elsewhere. Lines start with a space, - or +. Paths are relative to the workspace.";

#[derive(Debug)]
enum Change<'a> {
    Add {
        path: &'a str,
        content: String,
    },
    Delete {
        path: &'a str,
    },
    Update {
        path: &'a str,
        to: Option<&'a str>,
        hunks: Vec<Hunk<'a>>,
    },
}

#[derive(Debug, Default)]
struct Hunk<'a> {
    /// A line to find first, which the edit comes after.
    after: Option<&'a str>,
    lines: Vec<Line<'a>>,
    at_end: bool,
}

#[derive(Clone, Copy, Debug)]
enum Line<'a> {
    Keep(&'a str),
    Remove(&'a str),
    Add(&'a str),
}

/// Every path `patch` would change.
pub fn files(patch: &str) -> Result<Vec<&str>> {
    Ok(parse(patch)?
        .into_iter()
        .flat_map(|change| match change {
            Change::Add { path, .. } | Change::Delete { path } => [Some(path), None],
            Change::Update { path, to, .. } => [Some(path), to],
        })
        .flatten()
        .collect())
}

/// Apply `patch` to the files under `root`, and say what changed.
pub fn apply(patch: &str, root: &Path) -> Result<Vec<String>> {
    // One at a time: of two that change a file at the same moment, the later
    // would write over the other's change.
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
    let changes = parse(patch)?;
    let mut seen: Vec<&str> = Vec::new();
    // Work out every result before writing any of them.
    let mut writes: Vec<(PathBuf, String)> = Vec::new();
    let mut deletes: Vec<PathBuf> = Vec::new();
    let mut summary = Vec::new();
    for change in &changes {
        let path = match change {
            Change::Add { path, .. } | Change::Delete { path } | Change::Update { path, .. } => {
                path
            }
        };
        ensure!(
            !seen.contains(path),
            "{path} appears twice in the patch; put its edits under one heading"
        );
        seen.push(path);
        match change {
            Change::Add { path, content } => {
                let full = root.join(path);
                ensure!(
                    !full.exists(),
                    "{path} already exists; use Update File to change it"
                );
                writes.push((full, content.clone()));
                summary.push(format!("added {path}"));
            }
            Change::Delete { path } => {
                let full = root.join(path);
                ensure!(full.is_file(), "{path} is not a file");
                deletes.push(full);
                summary.push(format!("deleted {path}"));
            }
            Change::Update { path, to, hunks } => {
                let full = root.join(path);
                let before = std::fs::read_to_string(&full)
                    .with_context(|| format!("could not read {path}"))?;
                let after =
                    update(&before, hunks).with_context(|| format!("could not edit {path}"))?;
                if let Some(to) = to {
                    let target = root.join(to);
                    ensure!(!target.exists(), "{to} already exists");
                    writes.push((target, after));
                    deletes.push(full);
                    summary.push(format!("moved {path} to {to}"));
                } else {
                    writes.push((full, after));
                    summary.push(format!("updated {path}"));
                }
            }
        }
    }
    for (path, content) in writes {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, content)
            .with_context(|| format!("could not write {}", path.display()))?;
    }
    for path in deletes {
        std::fs::remove_file(&path)
            .with_context(|| format!("could not delete {}", path.display()))?;
    }
    Ok(summary)
}

fn parse(patch: &str) -> Result<Vec<Change<'_>>> {
    let mut lines = patch.trim().lines().peekable();
    ensure!(
        lines.next().map(str::trim) == Some("*** Begin Patch"),
        "the patch must start with *** Begin Patch"
    );
    let mut changes = Vec::new();
    loop {
        let line = lines
            .next()
            .context("the patch must end with *** End Patch")?;
        if line.trim() == "*** End Patch" {
            break;
        } else if let Some(path) = line.strip_prefix("*** Add File: ") {
            let mut content = String::new();
            while let Some(line) = lines.next_if(|line| !line.starts_with("*** ")) {
                let Some(line) = line.strip_prefix('+') else {
                    bail!(
                        "every line of the new file {path} must start with +, but found {line:?}"
                    );
                };
                content.push_str(line);
                content.push('\n');
            }
            changes.push(Change::Add {
                path: path.trim(),
                content,
            });
        } else if let Some(path) = line.strip_prefix("*** Delete File: ") {
            changes.push(Change::Delete { path: path.trim() });
        } else if let Some(path) = line.strip_prefix("*** Update File: ") {
            let to = lines
                .next_if(|line| line.starts_with("*** Move to: "))
                .map(|line| line["*** Move to: ".len()..].trim());
            let mut hunks: Vec<Hunk> = Vec::new();
            while let Some(line) =
                lines.next_if(|line| !line.starts_with("*** ") || line.trim() == "*** End of File")
            {
                if let Some(after) = line.strip_prefix("@@") {
                    let after = Some(after.trim()).filter(|after| !after.is_empty());
                    hunks.push(Hunk {
                        after,
                        ..Hunk::default()
                    });
                    continue;
                }
                if hunks.is_empty() {
                    hunks.push(Hunk::default());
                }
                let hunk = hunks.last_mut().expect("just added");
                if line.trim() == "*** End of File" {
                    hunk.at_end = true;
                } else if let Some(line) = line.strip_prefix('+') {
                    hunk.lines.push(Line::Add(line));
                } else if let Some(line) = line.strip_prefix('-') {
                    hunk.lines.push(Line::Remove(line));
                } else if let Some(line) = line.strip_prefix(' ') {
                    hunk.lines.push(Line::Keep(line));
                } else if line.is_empty() {
                    // Models often drop the space on an empty line.
                    hunk.lines.push(Line::Keep(line));
                } else {
                    bail!("lines in {path} must start with a space, - or +, but found {line:?}");
                }
            }
            let edits = hunks.iter().flat_map(|hunk| &hunk.lines);
            ensure!(
                to.is_some() || edits.into_iter().any(|line| !matches!(line, Line::Keep(_))),
                "the patch changes nothing in {path}"
            );
            changes.push(Change::Update {
                path: path.trim(),
                to,
                hunks,
            });
        } else if !line.trim().is_empty() {
            bail!("expected a *** Add, Update or Delete File line, but found {line:?}");
        }
    }
    ensure!(!changes.is_empty(), "the patch is empty");
    Ok(changes)
}

fn update(before: &str, hunks: &[Hunk]) -> Result<String> {
    let ending = if before.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    // Lines keep their endings, so lines we do not touch stay exactly as is.
    let lines: Vec<&str> = before.split_inclusive('\n').collect();
    let mut after = String::with_capacity(before.len());
    let mut at = 0;
    for hunk in hunks {
        let mut from = at;
        if let Some(line) = hunk.after {
            from = 1 + find(&lines, &[line], at, false)
                .with_context(|| format!("did not find the line {line:?}"))?;
        }
        let old: Vec<&str> = hunk
            .lines
            .iter()
            .filter_map(|line| match *line {
                Line::Keep(text) | Line::Remove(text) => Some(text),
                Line::Add(_) => None,
            })
            .collect();
        let start = if !old.is_empty() {
            find(&lines, &old, from, hunk.at_end)
                // The named line may itself be the first line of the edit.
                .or_else(|| find(&lines, &old, from.saturating_sub(1).max(at), hunk.at_end))
                .with_context(|| {
                    format!(
                        "did not find these lines; read the file again:\n{}",
                        old.join("\n")
                    )
                })?
        } else if hunk.after.is_some() {
            from
        } else {
            lines.len()
        };
        after.extend(lines[at..start].iter().copied());
        at = start;
        for line in &hunk.lines {
            match line {
                // The file's own version, in case the model's spacing differs.
                Line::Keep(_) => {
                    after.push_str(lines[at]);
                    at += 1;
                }
                Line::Remove(_) => at += 1,
                Line::Add(text) => {
                    if !after.is_empty() && !after.ends_with('\n') {
                        after.push_str(ending);
                    }
                    after.push_str(text);
                    after.push_str(ending);
                }
            }
        }
    }
    after.extend(lines[at..].iter().copied());
    Ok(after)
}

/// Where `wanted` appears in `lines` at or after `from`: exactly, else
/// ignoring trailing spaces, else ignoring all surrounding spaces.
fn find(lines: &[&str], wanted: &[&str], from: usize, at_end: bool) -> Option<usize> {
    let last = lines.len().checked_sub(wanted.len())?;
    let from = if at_end { last.max(from) } else { from };
    let same: [fn(&str, &str) -> bool; 3] = [
        |a, b| a.trim_end_matches(['\r', '\n']) == b,
        |a, b| a.trim_end() == b.trim_end(),
        |a, b| a.trim() == b.trim(),
    ];
    same.iter().find_map(|same| {
        (from..=last).find(|&at| lines[at..].iter().zip(wanted).all(|(a, b)| same(a, b)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `before` as one file, edited by the body of an Update File section.
    fn edit(before: &str, body: &str) -> Result<String> {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("f"), before).unwrap();
        let patch = format!("*** Begin Patch\n*** Update File: f\n{body}\n*** End Patch");
        apply(&patch, dir.path())?;
        Ok(std::fs::read_to_string(dir.path().join("f")).unwrap())
    }

    #[test]
    fn patches_to_one_file_at_the_same_moment_both_land() {
        let dir = tempfile::tempdir().unwrap();
        let lines = 3000;
        for _ in 0..20 {
            let body: String = (0..lines).map(|n| format!("line {n}\n")).collect();
            std::fs::write(dir.path().join("f"), body).unwrap();
            let start = std::sync::Barrier::new(2);
            std::thread::scope(|scope| {
                for at in [0, lines - 1] {
                    let (start, root) = (&start, dir.path());
                    scope.spawn(move || {
                        let patch = format!(
                            "*** Begin Patch\n*** Update File: f\n-line {at}\n+changed {at}\n*** End Patch"
                        );
                        start.wait();
                        apply(&patch, root).unwrap();
                    });
                }
            });
            let after = std::fs::read_to_string(dir.path().join("f")).unwrap();
            assert_eq!(after.matches("changed").count(), 2);
        }
    }

    #[test]
    fn edits_land_where_they_should() {
        for (name, before, body, after) in [
            ("replace", "a\nb\nc\n", "@@\n a\n-b\n+B\n c", "a\nB\nc\n"),
            ("no @@ line", "a\nb\n", " a\n-b\n+B", "a\nB\n"),
            (
                "added lines keep their order around repeated text",
                "x\ny\n",
                "@@\n+y\n x\n+x\n y\n+z",
                "y\nx\nx\ny\nz\n",
            ),
            (
                "the named line picks between matches",
                "fn a\n  go\nfn b\n  go\n",
                "@@ fn b\n-  go\n+  stop",
                "fn a\n  go\nfn b\n  stop\n",
            ),
            (
                "the named line may be repeated in the edit",
                "fn a\n  go\n",
                "@@ fn a\n fn a\n-  go\n+  stop",
                "fn a\n  stop\n",
            ),
            (
                "two edits",
                "a\nb\nc\nd\n",
                "@@\n-a\n+A\n@@\n-d\n+D",
                "A\nb\nc\nD\n",
            ),
            ("only additions go last", "a\n", "@@\n+b", "a\nb\n"),
            (
                "end of file",
                "a\nb\na\n",
                "@@\n-a\n+z\n*** End of File",
                "a\nb\nz\n",
            ),
            (
                "unchanged lines keep the file's spacing",
                "\ta  \nb\n",
                "@@\n a\n-b\n+c",
                "\ta  \nc\n",
            ),
            (
                "windows endings",
                "a\r\nb\r\n",
                "@@\n a\n-b\n+c",
                "a\r\nc\r\n",
            ),
            ("no newline at the end", "a\nb", "@@\n b\n+c", "a\nb\nc\n"),
            (
                "untouched end without newline",
                "a\nb",
                "@@\n-a\n+A\n b",
                "A\nb",
            ),
            (
                "a bare empty line is context",
                "a\n\nb\n",
                "@@\n a\n\n-b\n+c",
                "a\n\nc\n",
            ),
        ] {
            assert_eq!(edit(before, body).unwrap(), after, "{name}");
        }
    }

    #[test]
    fn a_patch_that_does_not_fit_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("f"), "a\n").unwrap();
        for body in [
            "*** Add File: new\n+x\n*** Update File: f\n@@\n-missing\n+y",
            "*** Add File: f\n+x",
            "*** Add File: new\nx",
            "*** Delete File: nope",
            "*** Update File: f\n@@\n a",
            "*** Update File: f\n@@\n-a\n+b\n*** Update File: f\n@@\n-a\n+c",
            "",
        ] {
            let patch = format!("*** Begin Patch\n{body}\n*** End Patch");
            assert!(apply(&patch, root).is_err(), "{body}");
            assert!(!root.join("new").exists(), "{body}");
            assert_eq!(std::fs::read_to_string(root.join("f")).unwrap(), "a\n");
        }
        assert!(apply("*** Begin Patch\n*** Delete File: f", root).is_err());
        assert!(root.join("f").exists());
    }

    #[test]
    fn files_are_added_moved_and_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("old"), "a\n").unwrap();
        std::fs::write(root.join("gone"), "").unwrap();
        let summary = apply(
            "*** Begin Patch\n*** Add File: deep/er/new\n+one\n+\n*** Update File: old\n*** Move to: moved\n@@\n-a\n+b\n*** Delete File: gone\n*** End Patch\n",
            root,
        )
        .unwrap();
        assert_eq!(
            summary,
            ["added deep/er/new", "moved old to moved", "deleted gone"]
        );
        let read = |path| std::fs::read_to_string(root.join(path)).unwrap();
        assert_eq!(read("deep/er/new"), "one\n\n");
        assert_eq!(read("moved"), "b\n");
        assert!(!root.join("old").exists() && !root.join("gone").exists());
    }
}
